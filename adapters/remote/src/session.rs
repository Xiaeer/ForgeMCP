//! One bounded stdio child per authenticated MCP session. Responses are
//! matched by request ID so a cancellation or disconnected HTTP caller
//! cannot hand its result to another request.
use crate::App;
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;

struct InFlight {
    started: Instant,
    reply: oneshot::Sender<Value>,
}

type Pending = Arc<Mutex<HashMap<String, InFlight>>>;
const RESPONSE_LIMIT: u64 = 20 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(110);

pub struct Session {
    pub protocol: &'static str,
    initialized: AtomicBool,
    input: AsyncMutex<ChildStdin>,
    pending: Pending,
    cancel: CancellationToken,
}

impl Session {
    pub fn open(app: &App, protocol: &'static str) -> Result<Arc<Self>> {
        let slot = app.slots.clone().try_acquire_owned()?;
        let config = &app.config;
        let mut command = Command::new(&config.core);
        command.env_clear();
        // Preserve system paths required by the locally installed Core. No
        // OAuth data, inbound headers, proxy passwords or service settings.
        for name in [
            "SystemRoot",
            "SystemDrive",
            "windir",
            "ComSpec",
            "OS",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "LOCALAPPDATA",
            "APPDATA",
            "USERPROFILE",
            "PATH",
            "PATHEXT",
            "TEMP",
            "TMP",
            "HOME",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .current_dir(config.core.parent().expect("absolute Core file"))
            .args([
                "serve",
                "--client",
                &config.client,
                "--max-access",
                &config.max_access,
            ]);
        if let Some(path) = &config.data_root {
            command.arg("--data-root").arg(path);
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let pending = Pending::default();
        let cancel = CancellationToken::new();
        let session = Arc::new(Self {
            protocol,
            initialized: AtomicBool::new(false),
            input: AsyncMutex::new(input),
            pending: pending.clone(),
            cancel: cancel.clone(),
        });
        tokio::spawn(async move {
            let _slot = slot;
            tokio::select! {
                _ = cancel.cancelled() => (),
                _ = read_responses(output, &pending) => (),
                _ = child.wait() => (),
            }
            cancel.cancel();
            pending.lock().unwrap().clear();
            // The session owner drops stdin on normal closure. Allow Core to
            // drain MXC cancellation and history cleanup before forcing exit.
            if tokio::time::timeout(Duration::from_secs(4), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        });
        Ok(session)
    }

    pub fn live(&self) -> bool {
        // Dropping an HTTP request also drops its timeout. Keep the ID
        // reserved until Core answers, and reap a stuck child on the next
        // sweep. Reusing an orphaned ID could misdirect a delayed response.
        !self.cancel.is_cancelled()
            && self
                .pending
                .lock()
                .unwrap()
                .values()
                .all(|entry| entry.started.elapsed() < REQUEST_TIMEOUT)
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub fn initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    pub async fn send(&self, message: &Value) -> Result<Option<Value>> {
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("Session closed."),
            result = tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(message)) => result,
        };
        if result.is_err() {
            self.stop();
        }
        result?
    }

    async fn exchange(&self, message: &Value) -> Result<Option<Value>> {
        let mut bytes = serde_json::to_vec(message)?;
        bytes.push(b'\n');
        let mut input = self.input.lock().await;
        ensure!(self.live());
        let init = message["method"] == "notifications/initialized";
        if init && self.initialized() {
            return Ok(None);
        }
        let reply = if let Some(id) = message.get("id") {
            let mut pending = self.pending.lock().unwrap();
            let key = id.to_string();
            ensure!(
                pending.len() < 32 && !pending.contains_key(&key),
                "Pending request limit or duplicate request ID."
            );
            let (tx, rx) = oneshot::channel();
            pending.insert(
                key,
                InFlight {
                    started: Instant::now(),
                    reply: tx,
                },
            );
            Some(rx)
        } else {
            None
        };
        // A cancelled partial write invalidates framing. Never reuse it or
        // replay a possibly mutating call automatically.
        let guard = self.cancel.clone().drop_guard();
        input.write_all(&bytes).await?;
        input.flush().await?;
        drop(bytes);
        if init {
            self.initialized.store(true, Ordering::Release);
        }
        guard.disarm();
        drop(input);
        match reply {
            Some(rx) => Ok(Some(rx.await?)),
            None => Ok(None),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn read_responses(output: ChildStdout, pending: &Pending) -> Result<()> {
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        (&mut reader)
            .take(RESPONSE_LIMIT)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.last() == Some(&b'\n'));
        let message: Value = serde_json::from_slice(&line)?;
        ensure!(message["jsonrpc"] == "2.0");
        let Some(id) = message.get("id") else {
            // No server subscriptions are advertised on this JSON-only endpoint.
            ensure!(message["method"].is_string());
            continue;
        };
        ensure!(message.get("result").is_some() ^ message.get("error").is_some());
        let Some(sender) = pending.lock().unwrap().remove(&id.to_string()) else {
            bail!("Unexpected Core response ID.")
        };
        let _ = sender.reply.send(message);
    }
}

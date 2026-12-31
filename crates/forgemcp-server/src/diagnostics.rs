use anyhow::{Context, Result, bail};
use chrono::Utc;
use forgemcp_runner::{NativeShellAccess, RunnerError, ShellExecutionResult};
use rmcp::ErrorData;
use rmcp::model::{CallToolResult, RequestId};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const QUEUE_CAPACITY: usize = 256;
const MAX_LABEL_CHARS: usize = 128;
const MAX_PATH_CHARS: usize = 1_000;
const MAX_PATHS: usize = 8;
const MAX_COMMAND_BYTES: usize = 4 * forgemcp_runner::MAX_SHELL_COMMAND_CHARS;
const MAX_OUTPUT_TAIL_BYTES: usize = 8 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum LogLevel {
    #[default]
    Off,
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "off" => Ok(Self::Off),
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            _ => bail!("Core log level must be one of: off, error, warn, info, debug."),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum DiagnosticDestination {
    #[default]
    Stderr,
    File(PathBuf),
    Directory(PathBuf),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiagnosticConfiguration {
    pub level: LogLevel,
    pub destination: DiagnosticDestination,
}

#[derive(Clone, Default)]
pub(crate) struct Diagnostics(Option<Arc<LogState>>);

struct LogState {
    level: LogLevel,
    sender: SyncSender<Value>,
    dropped: Arc<AtomicU64>,
    sequence: AtomicU64,
}

pub(crate) struct DiagnosticWorker {
    done: mpsc::Receiver<()>,
    thread: thread::JoinHandle<()>,
}

impl DiagnosticWorker {
    pub(crate) fn finish(self) {
        // A blocked diagnostic sink must not indefinitely delay Core shutdown.
        if self.done.recv_timeout(Duration::from_secs(1)).is_ok() {
            let _ = self.thread.join();
        }
    }
}

fn open_log_file(path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| {
            format!(
                "Core diagnostic log must be a new writable file: {}",
                path.display()
            )
        })
}

impl Diagnostics {
    pub(crate) fn start(
        configuration: &DiagnosticConfiguration,
    ) -> Result<(Self, Option<DiagnosticWorker>)> {
        if configuration.level == LogLevel::Off {
            return Ok((Self::default(), None));
        }
        let writer: Box<dyn Write + Send> = match &configuration.destination {
            DiagnosticDestination::Stderr => Box::new(std::io::stderr()),
            DiagnosticDestination::File(path) => Box::new(open_log_file(path)?),
            DiagnosticDestination::Directory(directory) => {
                std::fs::create_dir_all(directory)
                    .context("Core diagnostic log directory could not be created.")?;
                let path = directory.join(format!(
                    "core-{}-{}-{}.jsonl",
                    Utc::now().format("%Y%m%dT%H%M%S%.6fZ"),
                    std::process::id(),
                    uuid::Uuid::new_v4(),
                ));
                Box::new(open_log_file(&path)?)
            }
        };
        Self::with_writer(configuration.level, writer)
    }

    fn with_writer(
        level: LogLevel,
        mut writer: Box<dyn Write + Send>,
    ) -> Result<(Self, Option<DiagnosticWorker>)> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let worker_dropped = dropped.clone();
        let (finished, done) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("forgemcp-diagnostics".to_owned())
            .spawn(move || {
                for record in receiver {
                    let lost = worker_dropped.swap(0, Ordering::Relaxed);
                    let result = if lost > 0 && level >= LogLevel::Warn {
                        write_record(
                            &mut writer,
                            &event(
                                LogLevel::Warn,
                                "diagnostic_events_dropped",
                                [("count", Value::from(lost))],
                            ),
                        )
                    } else {
                        Ok(())
                    };
                    if result
                        .and_then(|()| write_record(&mut writer, &record))
                        .is_err()
                    {
                        break;
                    }
                }
                let lost = worker_dropped.swap(0, Ordering::Relaxed);
                if lost > 0 && level >= LogLevel::Warn {
                    let _ = write_record(
                        &mut writer,
                        &event(
                            LogLevel::Warn,
                            "diagnostic_events_dropped",
                            [("count", Value::from(lost))],
                        ),
                    );
                }
                let _ = writer.flush();
                let _ = finished.send(());
            })
            .context("Core diagnostic writer could not start.")?;
        Ok((
            Self(Some(Arc::new(LogState {
                level,
                sender,
                dropped,
                sequence: AtomicU64::new(1),
            }))),
            Some(DiagnosticWorker { done, thread }),
        ))
    }

    fn enabled(&self, level: LogLevel) -> bool {
        self.0.as_ref().is_some_and(|state| state.level >= level)
    }

    fn emit(&self, level: LogLevel, record: Value) {
        if let Some(state) = &self.0
            && state.level >= level
            && state.sender.try_send(record).is_err()
        {
            state.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn start_call(
        &self,
        rpc_id: &RequestId,
        tool: &str,
        arguments: Option<&Map<String, Value>>,
    ) -> Option<CallGuard> {
        let state = self.0.as_ref()?;
        let command_sha256 = (self.enabled(LogLevel::Debug)
            && matches!(
                tool,
                "execute_project_shell" | "execute_project_shell_write"
            ))
        .then(|| {
            arguments
                .and_then(|args| args.get("command"))
                .and_then(Value::as_str)
                .map(|command| format!("{:x}", Sha256::digest(command.as_bytes())))
        })
        .flatten();
        let context = CallContext {
            diagnostics: self.clone(),
            call_id: state.sequence.fetch_add(1, Ordering::Relaxed),
            rpc_id: bounded_id(rpc_id),
            tool: bounded_string(tool, MAX_LABEL_CHARS),
            project: arguments
                .and_then(|args| args.get("project"))
                .and_then(Value::as_str)
                .map(|value| bounded_string(value, MAX_LABEL_CHARS)),
            command_sha256,
        };
        let guard = CallGuard {
            context,
            started: Instant::now(),
            finished: false,
        };
        if self.enabled(LogLevel::Info) {
            let mut record = guard.context.event(LogLevel::Info, "tool_start");
            if self.enabled(LogLevel::Debug) {
                record["arguments"] =
                    argument_summary(arguments, guard.context.command_sha256.is_some());
            }
            self.emit(LogLevel::Info, record);
        }
        Some(guard)
    }
}

#[derive(Clone)]
pub(crate) struct CallContext {
    diagnostics: Diagnostics,
    call_id: u64,
    rpc_id: Value,
    tool: String,
    project: Option<String>,
    command_sha256: Option<String>,
}

impl CallContext {
    fn event(&self, level: LogLevel, name: &'static str) -> Value {
        let mut record = event(
            level,
            name,
            [
                ("callId", Value::from(self.call_id)),
                ("rpcId", self.rpc_id.clone()),
                ("tool", Value::from(self.tool.clone())),
            ],
        );
        if let Some(project) = &self.project {
            record["project"] = Value::from(project.clone());
        }
        if let Some(command_sha256) = &self.command_sha256 {
            record["commandSha256"] = Value::from(command_sha256.clone());
        }
        record
    }
}

tokio::task_local! {
    static ACTIVE_CALL: CallContext;
}

pub(crate) fn capture_call() -> Option<CallContext> {
    ACTIVE_CALL.try_with(Clone::clone).ok()
}

pub(crate) async fn with_call_context<T>(
    context: Option<CallContext>,
    work: impl Future<Output = T>,
) -> T {
    match context {
        Some(context) => ACTIVE_CALL.scope(context, work).await,
        None => work.await,
    }
}

pub(crate) fn task_queued(task_id: uuid::Uuid) {
    let _ = ACTIVE_CALL.try_with(|context| {
        if context.diagnostics.enabled(LogLevel::Info) {
            let mut record = context.event(LogLevel::Info, "task_queued");
            record["taskId"] = Value::from(task_id.to_string());
            context.diagnostics.emit(LogLevel::Info, record);
        }
    });
}

pub(crate) fn task_wait_handoff(task_id: uuid::Uuid) {
    let _ = ACTIVE_CALL.try_with(|context| {
        if context.diagnostics.enabled(LogLevel::Info) {
            let mut record = context.event(LogLevel::Info, "task_wait_handoff");
            record["taskId"] = Value::from(task_id.to_string());
            context.diagnostics.emit(LogLevel::Info, record);
        }
    });
}

pub(crate) struct CommandGuard {
    context: CallContext,
    started: Instant,
    cwd: String,
    access: &'static str,
    network: &'static str,
    timeout_seconds: u64,
    task_id: Option<uuid::Uuid>,
    finished: bool,
}

pub(crate) fn start_command(
    cwd: &str,
    access: NativeShellAccess,
    network: &'static str,
    timeout_seconds: u64,
    task_id: Option<uuid::Uuid>,
) -> Option<CommandGuard> {
    let context = capture_call()?;
    let guard = CommandGuard {
        context,
        started: Instant::now(),
        cwd: bounded_string(cwd, MAX_PATH_CHARS),
        access: match access {
            NativeShellAccess::ReadOnly => "read-only",
            NativeShellAccess::WorkspaceWrite => "workspace-write",
        },
        network,
        timeout_seconds,
        task_id,
        finished: false,
    };
    if guard.context.diagnostics.enabled(LogLevel::Info) {
        guard
            .context
            .diagnostics
            .emit(LogLevel::Info, guard.event(LogLevel::Info, "command_start"));
    }
    Some(guard)
}

impl CommandGuard {
    fn event(&self, level: LogLevel, name: &'static str) -> Value {
        let mut record = self.context.event(level, name);
        record["cwd"] = Value::from(self.cwd.clone());
        record["access"] = Value::from(self.access);
        record["network"] = Value::from(self.network);
        record["timeoutSeconds"] = Value::from(self.timeout_seconds);
        record["executionMode"] = Value::from(if self.task_id.is_some() {
            "background"
        } else {
            "wait"
        });
        if let Some(task_id) = self.task_id {
            record["taskId"] = Value::from(task_id.to_string());
        }
        record
    }

    pub(crate) fn finish(
        &mut self,
        result: &std::result::Result<ShellExecutionResult, RunnerError>,
        cancellation_requested: bool,
    ) {
        self.finished = true;
        let (level, outcome) = match result {
            Ok(execution) if execution.result.timed_out => (LogLevel::Warn, "timed-out"),
            Ok(execution) if execution.result.output_limit_exceeded => {
                (LogLevel::Warn, "output-limit")
            }
            Ok(execution) if execution.result.exit_code == Some(0) => (
                if cancellation_requested {
                    LogLevel::Warn
                } else {
                    LogLevel::Info
                },
                "succeeded",
            ),
            Ok(_) => (LogLevel::Error, "failed"),
            Err(error) if error.is_cancelled() => (LogLevel::Warn, "cancelled"),
            Err(_) => (LogLevel::Error, "runner-error"),
        };
        if !self.context.diagnostics.enabled(level) {
            return;
        }
        let mut record = self.event(level, "command_end");
        record["outcome"] = Value::from(outcome);
        record["durationMs"] = elapsed(self.started);
        record["cancellationRequested"] = Value::from(cancellation_requested);
        match result {
            Ok(execution) => {
                let result = &execution.result;
                record["exitCode"] = result.exit_code.map_or(Value::Null, Value::from);
                record["signal"] = result.signal.as_deref().map_or(Value::Null, Value::from);
                record["timedOut"] = Value::from(result.timed_out);
                record["outputLimitExceeded"] = Value::from(result.output_limit_exceeded);
                record["terminationRequestedByServer"] =
                    Value::from(result.termination_requested_by_server);
                record["terminationReason"] = result
                    .termination_reason
                    .map_or(Value::Null, |reason| Value::from(reason.as_str()));
                record["commandDurationMs"] = Value::from(result.duration_ms);
                record["outputTruncated"] = Value::from(result.truncated);
                record["stdoutBytes"] = Value::from(result.stdout.len());
                record["stderrBytes"] = Value::from(result.stderr.len());
                if self.context.diagnostics.enabled(LogLevel::Debug) {
                    for (name, output) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
                        let tail = bounded_tail(output, MAX_OUTPUT_TAIL_BYTES);
                        record[format!("{name}Tail")] = Value::from(tail);
                        record[format!("{name}TailTruncated")] =
                            Value::from(tail.len() < output.len());
                    }
                }
            }
            Err(error) => {
                let message = bounded_prefix(error.message(), MAX_ERROR_BYTES);
                record["error"] = Value::from(message);
                record["errorTruncated"] = Value::from(message.len() < error.message().len());
            }
        }
        self.context.diagnostics.emit(level, record);
    }
}

impl Drop for CommandGuard {
    fn drop(&mut self) {
        if !self.finished && self.context.diagnostics.enabled(LogLevel::Warn) {
            let mut record = self.event(LogLevel::Warn, "command_end");
            record["outcome"] = Value::from("dropped");
            record["durationMs"] = elapsed(self.started);
            self.context.diagnostics.emit(LogLevel::Warn, record);
        }
    }
}

pub(crate) struct CallGuard {
    context: CallContext,
    started: Instant,
    finished: bool,
}

pub(crate) async fn run_call(
    call: Option<CallGuard>,
    cancellation: &CancellationToken,
    work: impl Future<Output = std::result::Result<CallToolResult, ErrorData>>,
) -> std::result::Result<CallToolResult, ErrorData> {
    let Some(mut call) = call else {
        return work.await;
    };
    let result = ACTIVE_CALL.scope(call.context.clone(), work).await;
    let cancellation_requested = cancellation.is_cancelled();
    let (level, outcome) = match &result {
        Err(_) => (LogLevel::Error, "rpc_error"),
        Ok(value) if value.is_error == Some(true) => (LogLevel::Error, "tool_error"),
        Ok(_) => (
            if cancellation_requested {
                LogLevel::Warn
            } else {
                LogLevel::Info
            },
            "success",
        ),
    };
    call.finish(
        level,
        outcome,
        result.as_ref().err().map(|error| error.code.0),
        Some(cancellation_requested),
    );
    result
}

impl CallGuard {
    fn finish(
        &mut self,
        level: LogLevel,
        outcome: &str,
        error_code: Option<i32>,
        cancellation_requested: Option<bool>,
    ) {
        self.finished = true;
        if !self.context.diagnostics.enabled(level) {
            return;
        }
        let mut record = self.context.event(level, "tool_end");
        record["outcome"] = Value::from(outcome);
        record["durationMs"] = elapsed(self.started);
        if let Some(code) = error_code {
            record["errorCode"] = Value::from(code);
        }
        if let Some(requested) = cancellation_requested {
            record["cancellationRequested"] = Value::from(requested);
        }
        self.context.diagnostics.emit(level, record);
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(LogLevel::Warn, "dropped", None, None);
        }
    }
}

pub(crate) struct PhaseGuard {
    context: CallContext,
    name: &'static str,
    started: Instant,
}

pub(crate) fn phase(name: &'static str) -> Option<PhaseGuard> {
    ACTIVE_CALL
        .try_with(|context| {
            if !context.diagnostics.enabled(LogLevel::Debug) {
                return None;
            }
            let mut record = context.event(LogLevel::Debug, "phase_start");
            record["phase"] = Value::from(name);
            context.diagnostics.emit(LogLevel::Debug, record);
            Some(PhaseGuard {
                context: context.clone(),
                name,
                started: Instant::now(),
            })
        })
        .ok()
        .flatten()
}

pub(crate) fn phase_timing(name: &str, started: Instant) {
    let _ = ACTIVE_CALL.try_with(|context| {
        if context.diagnostics.enabled(LogLevel::Debug) {
            let mut record = context.event(LogLevel::Debug, "phase_timing");
            record["phase"] = Value::from(bounded_string(name, MAX_LABEL_CHARS));
            record["durationMs"] = elapsed(started);
            context.diagnostics.emit(LogLevel::Debug, record);
        }
    });
}

pub(crate) fn blocking_phase<T>(guard: Option<PhaseGuard>, operation: impl FnOnce() -> T) -> T {
    match guard {
        Some(guard) => ACTIVE_CALL.sync_scope(guard.context.clone(), operation),
        None => operation(),
    }
}

pub(crate) fn execution_failure(error: &impl std::fmt::Display) {
    let _ = ACTIVE_CALL.try_with(|context| {
        if context.diagnostics.enabled(LogLevel::Error) {
            let mut record = context.event(LogLevel::Error, "execution_initialization_failed");
            // This is the existing local configuration diagnostic, never a
            // command output or tool parameter body. Host paths stay local.
            record["error"] = Value::from(bounded_string(&format!("{error:#}"), 4_096));
            context.diagnostics.emit(LogLevel::Error, record);
        }
    });
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        let mut record = self.context.event(LogLevel::Debug, "phase_end");
        record["phase"] = Value::from(self.name);
        record["durationMs"] = elapsed(self.started);
        self.context.diagnostics.emit(LogLevel::Debug, record);
    }
}

fn write_record(writer: &mut dyn Write, record: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    writer.write_all(&line)
}

fn event(
    level: LogLevel,
    name: &'static str,
    fields: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
    let mut record = Map::from_iter([
        ("time".to_owned(), Value::from(Utc::now().to_rfc3339())),
        ("level".to_owned(), Value::from(level.as_str())),
        ("event".to_owned(), Value::from(name)),
        ("pid".to_owned(), Value::from(std::process::id())),
    ]);
    record.extend(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value)),
    );
    Value::Object(record)
}

fn elapsed(started: Instant) -> Value {
    Value::from(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
}

fn bounded_string(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}

fn bounded_prefix(value: &str, maximum_bytes: usize) -> &str {
    let mut end = value.len().min(maximum_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn bounded_tail(value: &str, maximum_bytes: usize) -> &str {
    let mut start = value.len().saturating_sub(maximum_bytes);
    while !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

fn bounded_id(id: &RequestId) -> Value {
    match id {
        RequestId::Number(value) => Value::from(*value),
        RequestId::String(value) => Value::from(bounded_string(value, MAX_LABEL_CHARS)),
    }
}

fn argument_summary(arguments: Option<&Map<String, Value>>, include_command: bool) -> Value {
    let Some(arguments) = arguments else {
        return Value::Object(Map::new());
    };
    let mut summary = Map::new();
    for name in ["path", "cwd", "taskId", "executionMode"] {
        if let Some(value) = arguments.get(name).and_then(Value::as_str) {
            summary.insert(
                name.to_owned(),
                Value::from(bounded_string(value, MAX_PATH_CHARS)),
            );
        }
    }
    for name in [
        "timeoutSeconds",
        "startLine",
        "endLine",
        "limit",
        "maxResults",
        "staged",
    ] {
        if let Some(value) = arguments.get(name)
            && (value.is_number() || value.is_boolean())
        {
            summary.insert(name.to_owned(), value.clone());
        }
    }
    if let Some(paths) = arguments.get("paths").and_then(Value::as_array) {
        summary.insert("pathCount".to_owned(), Value::from(paths.len()));
        summary.insert(
            "paths".to_owned(),
            Value::Array(
                paths
                    .iter()
                    .take(MAX_PATHS)
                    .filter_map(Value::as_str)
                    .map(|value| Value::from(bounded_string(value, MAX_PATH_CHARS)))
                    .collect(),
            ),
        );
    }
    for name in ["command", "content", "query", "pattern", "replacement"] {
        if let Some(value) = arguments.get(name).and_then(Value::as_str) {
            summary.insert(format!("{name}Bytes"), Value::from(value.len()));
        }
    }
    if include_command && let Some(command) = arguments.get("command").and_then(Value::as_str) {
        let captured = bounded_prefix(command, MAX_COMMAND_BYTES);
        summary.insert("command".to_owned(), Value::from(captured));
        summary.insert(
            "commandTruncated".to_owned(),
            Value::from(captured.len() < command.len()),
        );
    }
    Value::Object(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{ContentBlock, ErrorCode};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        fn records(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap();
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    fn call(diagnostics: &Diagnostics, arguments: &Value) -> Option<CallGuard> {
        diagnostics.start_call(&RequestId::Number(0), "fixture_tool", arguments.as_object())
    }

    #[test]
    fn off_does_not_open_a_file_start_a_worker_or_capture_arguments() {
        let file = std::env::temp_dir()
            .join(format!("forgemcp-off-{}", uuid::Uuid::new_v4()))
            .join("nonexistent-parent")
            .join("diagnostics.jsonl");
        let directory = file.parent().unwrap();
        for destination in [
            DiagnosticDestination::File(file.clone()),
            DiagnosticDestination::Directory(directory.to_path_buf()),
        ] {
            let (diagnostics, worker) = Diagnostics::start(&DiagnosticConfiguration {
                level: LogLevel::Off,
                destination,
            })
            .unwrap();
            assert!(worker.is_none());
            assert!(diagnostics.0.is_none());
            assert!(call(&diagnostics, &json!({"content":"secret"})).is_none());
            assert!(!directory.exists());
        }
    }

    #[tokio::test]
    async fn levels_filter_success_failure_and_phases_and_keep_reused_ids_distinct() {
        for (level, count) in [
            (LogLevel::Error, 1),
            (LogLevel::Warn, 1),
            (LogLevel::Info, 4),
            (LogLevel::Debug, 6),
        ] {
            let capture = Capture::default();
            let (diagnostics, worker) =
                Diagnostics::with_writer(level, Box::new(capture.clone())).unwrap();
            let arguments = json!({"project":"alpha", "path":"marker.txt", "command":"secret-command", "content":"secret-content"});
            run_call(
                call(&diagnostics, &arguments),
                &CancellationToken::new(),
                async {
                    let _phase = phase("fixture_work");
                    Ok(CallToolResult::success(vec![]))
                },
            )
            .await
            .unwrap();
            let failure = run_call(
                call(&diagnostics, &arguments),
                &CancellationToken::new(),
                async {
                    Err(ErrorData::new(
                        ErrorCode::INVALID_PARAMS,
                        "invalid fixture",
                        None,
                    ))
                },
            )
            .await
            .unwrap_err();
            assert_eq!(failure.code, ErrorCode::INVALID_PARAMS);
            drop(diagnostics);
            worker.unwrap().finish();
            let records = capture.records();
            assert_eq!(records.len(), count, "{level:?}: {records:?}");
            assert!(records.iter().all(|record| record["rpcId"] == 0));
            let ended: Vec<_> = records
                .iter()
                .filter(|record| record["event"] == "tool_end")
                .collect();
            assert_eq!(ended.last().unwrap()["outcome"], "rpc_error");
            assert_eq!(
                ended.last().unwrap()["errorCode"],
                ErrorCode::INVALID_PARAMS.0
            );
            if level >= LogLevel::Info {
                assert_eq!(ended[0]["outcome"], "success");
                assert_ne!(ended[0]["callId"], ended[1]["callId"]);
            }
            let encoded = serde_json::to_string(&records).unwrap();
            assert!(!encoded.contains("secret-command"));
            assert!(!encoded.contains("secret-content"));
            if level == LogLevel::Debug {
                assert_eq!(records[0]["arguments"]["path"], "marker.txt");
                assert_eq!(records[0]["arguments"]["commandBytes"], 14);
            } else {
                assert!(
                    records
                        .iter()
                        .all(|record| record.get("arguments").is_none())
                );
            }
        }
    }

    #[tokio::test]
    async fn shell_command_text_is_debug_only_and_has_an_exact_digest_and_utf8_bound() {
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
        ] {
            let capture = Capture::default();
            let (diagnostics, worker) =
                Diagnostics::with_writer(level, Box::new(capture.clone())).unwrap();
            for command in [
                "Write-Output '中文'\nWrite-Error 'marker'".to_owned(),
                "界".repeat(MAX_COMMAND_BYTES / 3 + 100),
            ] {
                let arguments =
                    json!({"project":"alpha", "command":command, "content":"private-file-content"});
                run_call(
                    diagnostics.start_call(
                        &RequestId::Number(0),
                        "execute_project_shell",
                        arguments.as_object(),
                    ),
                    &CancellationToken::new(),
                    async { Ok(CallToolResult::success(vec![])) },
                )
                .await
                .unwrap();
            }
            drop(diagnostics);
            worker.unwrap().finish();
            let records = capture.records();
            let starts = records
                .iter()
                .filter(|record| record["event"] == "tool_start")
                .collect::<Vec<_>>();
            if level == LogLevel::Debug {
                let command = "Write-Output '中文'\nWrite-Error 'marker'";
                assert_eq!(starts[0]["arguments"]["command"], command);
                assert_eq!(starts[0]["arguments"]["commandTruncated"], false);
                assert_eq!(
                    starts[0]["commandSha256"],
                    format!("{:x}", Sha256::digest(command.as_bytes()))
                );
                let captured = starts[1]["arguments"]["command"].as_str().unwrap();
                assert!(captured.len() <= MAX_COMMAND_BYTES);
                assert!(captured.ends_with('界'));
                assert_eq!(starts[1]["arguments"]["commandTruncated"], true);
                assert_eq!(
                    starts[1]["arguments"]["commandBytes"],
                    (MAX_COMMAND_BYTES / 3 + 100) * 3
                );
                assert_ne!(starts[0]["commandSha256"], starts[1]["commandSha256"]);
            } else {
                assert!(
                    starts
                        .iter()
                        .all(|record| record.get("commandSha256").is_none())
                );
                assert!(
                    starts
                        .iter()
                        .all(|record| record["arguments"].get("command").is_none())
                );
            }
            assert!(
                !serde_json::to_string(&records)
                    .unwrap()
                    .contains("private-file-content")
            );
        }
    }

    fn command_result(exit_code: u32, timed_out: bool) -> ShellExecutionResult {
        ShellExecutionResult {
            result: forgemcp_runner::CommandResult {
                command: "test-command".to_owned(),
                exit_code: Some(exit_code),
                signal: None,
                timed_out,
                truncated: false,
                output_limit_exceeded: false,
                termination_requested_by_server: timed_out,
                termination_reason: timed_out
                    .then_some(forgemcp_runner::CommandTerminationReason::Timeout),
                duration_ms: if timed_out { 120_017 } else { 5 },
                stdout: format!(
                    "{}\nlast stdout marker",
                    "中文".repeat(MAX_OUTPUT_TAIL_BYTES)
                ),
                stderr: format!(
                    "{}\nlast stderr marker",
                    "错误".repeat(MAX_OUTPUT_TAIL_BYTES)
                ),
            },
            changes: vec![],
            truncated: false,
            history_recorded: false,
        }
    }

    #[tokio::test]
    async fn command_results_distinguish_timeout_failure_cancellation_and_bounded_debug_output() {
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
        ] {
            let capture = Capture::default();
            let (diagnostics, worker) =
                Diagnostics::with_writer(level, Box::new(capture.clone())).unwrap();
            let mut limited = command_result(122, false);
            limited.result.output_limit_exceeded = true;
            limited.result.truncated = true;
            limited.result.termination_requested_by_server = true;
            limited.result.termination_reason =
                Some(forgemcp_runner::CommandTerminationReason::OutputLimit);
            for result in [
                Ok(command_result(0, false)),
                Ok(command_result(124, true)),
                Ok(command_result(7, false)),
                Ok(limited),
                Err(RunnerError::cancelled()),
                Err(RunnerError::denied("helper handshake failed")),
            ] {
                run_call(
                    call(&diagnostics, &json!({"project":"alpha"})),
                    &CancellationToken::new(),
                    async {
                        let mut command =
                            start_command(".", NativeShellAccess::ReadOnly, "none", 120, None)
                                .unwrap();
                        command.finish(
                            &result,
                            result.as_ref().err().is_some_and(RunnerError::is_cancelled),
                        );
                        // An ordinary command failure is still a valid MCP result.
                        Ok(CallToolResult::success(vec![]))
                    },
                )
                .await
                .unwrap();
            }
            drop(diagnostics);
            worker.unwrap().finish();
            let records = capture.records();
            let commands = records
                .iter()
                .filter(|record| record["event"] == "command_end")
                .collect::<Vec<_>>();
            let expected = match level {
                LogLevel::Error => vec!["failed", "runner-error"],
                LogLevel::Warn => vec![
                    "timed-out",
                    "failed",
                    "output-limit",
                    "cancelled",
                    "runner-error",
                ],
                _ => vec![
                    "succeeded",
                    "timed-out",
                    "failed",
                    "output-limit",
                    "cancelled",
                    "runner-error",
                ],
            };
            assert_eq!(
                commands
                    .iter()
                    .map(|record| record["outcome"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
            if level >= LogLevel::Warn {
                let timeout = commands
                    .iter()
                    .find(|record| record["outcome"] == "timed-out")
                    .unwrap();
                assert_eq!(timeout["exitCode"], 124);
                assert_eq!(timeout["timedOut"], true);
                assert_eq!(timeout["terminationReason"], "timeout");
                assert_eq!(timeout["commandDurationMs"], 120_017);
                assert_eq!(timeout["cancellationRequested"], false);
                assert_eq!(
                    commands
                        .iter()
                        .find(|record| record["outcome"] == "cancelled")
                        .unwrap()["cancellationRequested"],
                    true
                );
            }
            if level == LogLevel::Debug {
                let timeout = commands
                    .iter()
                    .find(|record| record["outcome"] == "timed-out")
                    .unwrap();
                for name in ["stdout", "stderr"] {
                    let tail = timeout[format!("{name}Tail")].as_str().unwrap();
                    assert!(tail.len() <= MAX_OUTPUT_TAIL_BYTES);
                    assert!(tail.ends_with(&format!("last {name} marker")));
                    assert_eq!(timeout[format!("{name}TailTruncated")], true);
                }
                assert!(
                    records
                        .iter()
                        .filter(|record| record["event"] == "tool_end")
                        .all(|record| record["outcome"] == "success")
                );
            } else {
                assert!(
                    !serde_json::to_string(&records)
                        .unwrap()
                        .contains("last stdout marker")
                );
                assert!(
                    !serde_json::to_string(&records)
                        .unwrap()
                        .contains("last stderr marker")
                );
            }
            assert_eq!(commands.last().unwrap()["error"], "helper handshake failed");
        }
    }

    #[tokio::test]
    async fn dropped_command_records_a_terminal_event_without_claiming_an_exit_status() {
        let capture = Capture::default();
        let (diagnostics, worker) =
            Diagnostics::with_writer(LogLevel::Debug, Box::new(capture.clone())).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                run_call(
                    call(&diagnostics, &json!({})),
                    &CancellationToken::new(),
                    async {
                        let _command =
                            start_command(".", NativeShellAccess::ReadOnly, "none", 120, None)
                                .unwrap();
                        std::future::pending().await
                    },
                )
            )
            .await
            .is_err()
        );
        drop(diagnostics);
        worker.unwrap().finish();
        let records = capture.records();
        let command = records
            .iter()
            .find(|record| record["event"] == "command_end")
            .unwrap();
        assert_eq!(command["outcome"], "dropped");
        assert!(command.get("exitCode").is_none());
        assert!(command.get("timedOut").is_none());
    }

    #[tokio::test]
    async fn tool_errors_and_cancelled_success_are_not_misreported() {
        let capture = Capture::default();
        let (diagnostics, worker) =
            Diagnostics::with_writer(LogLevel::Warn, Box::new(capture.clone())).unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        run_call(call(&diagnostics, &json!({})), &cancellation, async {
            Ok(CallToolResult::success(vec![]))
        })
        .await
        .unwrap();
        let error = run_call(
            call(&diagnostics, &json!({})),
            &CancellationToken::new(),
            async {
                Ok(CallToolResult::error(vec![ContentBlock::text(
                    "secret-error-body",
                )]))
            },
        )
        .await
        .unwrap();
        assert_eq!(error.is_error, Some(true));
        drop(diagnostics);
        worker.unwrap().finish();
        let records = capture.records();
        assert_eq!(records[0]["outcome"], "success");
        assert_eq!(records[0]["cancellationRequested"], true);
        assert_eq!(records[1]["outcome"], "tool_error");
        assert!(
            !serde_json::to_string(&records)
                .unwrap()
                .contains("secret-error-body")
        );
    }

    #[tokio::test]
    async fn dropped_request_records_its_unfinished_phase_and_terminal_state() {
        let capture = Capture::default();
        let (diagnostics, worker) =
            Diagnostics::with_writer(LogLevel::Debug, Box::new(capture.clone())).unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(20),
            run_call(
                call(&diagnostics, &json!({})),
                &CancellationToken::new(),
                async {
                    let _phase = phase("fixture_wait");
                    std::future::pending().await
                },
            ),
        )
        .await;
        assert!(result.is_err());
        drop(diagnostics);
        worker.unwrap().finish();
        let records = capture.records();
        assert_eq!(records[1]["event"], "phase_start");
        assert_eq!(records[1]["phase"], "fixture_wait");
        assert_eq!(records.last().unwrap()["outcome"], "dropped");
    }

    struct BlockedWriter {
        started: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
        capture: Capture,
    }

    impl Write for BlockedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.capture.write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn blocked_writer_and_full_queue_do_not_block_request_producer() {
        let (started, observed) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let capture = Capture::default();
        let (diagnostics, worker) = Diagnostics::with_writer(
            LogLevel::Info,
            Box::new(BlockedWriter {
                started: Some(started),
                release: gate,
                capture: capture.clone(),
            }),
        )
        .unwrap();
        drop(call(&diagnostics, &json!({})));
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        let (finished, completion) = mpsc::channel();
        let producer = thread::spawn(move || {
            for _ in 0..QUEUE_CAPACITY * 2 {
                let mut call = call(&diagnostics, &json!({})).unwrap();
                call.finish(LogLevel::Info, "success", None, Some(false));
            }
            let lost = diagnostics
                .0
                .as_ref()
                .unwrap()
                .dropped
                .load(Ordering::Relaxed);
            finished.send(lost).unwrap();
        });
        let outcome = completion.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        producer.join().unwrap();
        assert!(outcome.unwrap() > 0);
        worker.unwrap().finish();
        assert!(
            capture
                .records()
                .iter()
                .any(|record| record["event"] == "diagnostic_events_dropped")
        );
    }

    #[test]
    fn argument_summary_bounds_arrays_and_never_copies_parameter_bodies() {
        let arguments = json!({"paths":vec!["x".repeat(2_000); 100],
            "command":"secret", "content":"secret", "query":"secret", "file":{"url":"secret"},
            "operations":[{"content":"secret"}]});
        let summary = argument_summary(arguments.as_object(), false);
        assert_eq!(summary["pathCount"], 100);
        assert_eq!(summary["paths"].as_array().unwrap().len(), MAX_PATHS);
        assert_eq!(summary["paths"][0].as_str().unwrap().len(), MAX_PATH_CHARS);
        assert!(!serde_json::to_string(&summary).unwrap().contains("secret"));
    }

    struct FailedWriter;

    impl Write for FailedWriter {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "fixture sink failed",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn diagnostic_io_failure_preserves_tool_results() {
        let (diagnostics, worker) =
            Diagnostics::with_writer(LogLevel::Debug, Box::new(FailedWriter)).unwrap();
        for _ in 0..2 {
            let output = run_call(
                call(&diagnostics, &json!({})),
                &CancellationToken::new(),
                async {
                    let _phase = phase("fixture_work");
                    Ok(CallToolResult::success(vec![ContentBlock::text(
                        "fixture-result",
                    )]))
                },
            )
            .await
            .unwrap();
            assert_eq!(output.is_error, Some(false));
            assert_eq!(output.content.len(), 1);
        }
        drop(diagnostics);
        worker.unwrap().finish();
    }
}

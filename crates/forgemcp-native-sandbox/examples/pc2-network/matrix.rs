//! The host publishes its ephemeral ports only once every parent and child
//! in the batch has a listening socket or an explicit listen error.
use super::endpoint::{Endpoint, Hello, Outcome, Sample, Transport};
use forgemcp_protocol::shell_network::NetworkSwitches;
use mxc_sdk::v1::configs::ProcessContainerConfig;
use mxc_sdk::v1::{
    self, ContainerRequest, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
    NetworkIngressPolicy, NetworkPolicy, UiPolicy, WaitResult,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};

const ROLES: [&str; 2] = ["parent", "child"];
const TRANSPORTS: [Transport; 2] = [Transport::Tcp, Transport::Udp];
const READY_LIMIT: Duration = Duration::from_secs(12);

fn switches(bits: u8) -> NetworkSwitches {
    NetworkSwitches {
        egress_default: bits & 4 != 0,
        ingress_default: bits & 2 != 0,
        host_loopback: bits & 1 != 0,
    }
}

fn request(exe: &Path, scratch: &Path, ip: Ipv4Addr, bits: u8, fail: bool) -> ContainerRequest {
    let role = if fail { "--fail" } else { "--parent" };
    let command = format!(r#""{}" {role} {ip}"#, exe.display());
    container_policy(exe, scratch, bits, command)
}

pub(super) fn container_policy(
    exe: &Path,
    scratch: &Path,
    bits: u8,
    command: String,
) -> ContainerRequest {
    let action = |flag| {
        Some(if flag {
            NetworkAction::Allow
        } else {
            NetworkAction::Deny
        })
    };
    let flags = switches(bits);
    let private = scratch.display().to_string();
    let mut environment: Vec<_> = ["SystemRoot", "WINDIR", "SystemDrive", "ComSpec"]
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), env::var(key).ok()?)))
        .collect();
    for key in [
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        environment.push((key.to_owned(), private.clone()));
    }
    ContainerRequest {
        containment: Containment::ProcessContainer(ProcessContainerConfig::default()),
        filesystem: Some(FilesystemPolicy {
            readonly_paths: vec![exe.parent().unwrap().display().to_string()],
            readwrite_paths: vec![private.clone()],
            ..Default::default()
        }),
        working_directory: Some(private),
        environment: Some(environment),
        network: Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: action(flags.egress_default),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: action(flags.ingress_default),
                host_loopback: action(flags.host_loopback),
            }),
            runtime_config: None,
        }),
        ui: Some(UiPolicy {
            disable: false,
            ..Default::default()
        }),
        timeout_ms: Some(30_000),
        ..ContainerRequest::new(command)
    }
}

pub(super) fn publish(path: &Path, value: impl Serialize) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, serde_json::to_vec(&value)?)?;
    fs::rename(temporary, path)
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub(super) fn wait_until(mut check: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let start = Instant::now();
    while !check()? {
        if start.elapsed() >= READY_LIMIT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn guest(ip: Ipv4Addr, role: &str) -> io::Result<()> {
    thread::scope(|scope| {
        let tasks = TRANSPORTS.map(|protocol| {
            scope.spawn(move || {
                let id = format!("{role}-{protocol:?}");
                let endpoint = Endpoint::open(ip, protocol)?;
                publish(Path::new(&format!("{id}-guest")), endpoint.hello)?;
                let host = PathBuf::from(format!("{id}-host"));
                wait_until(|| host.try_exists())?;
                let result = endpoint.exchange(&read(&host)?);
                publish(Path::new(&format!("{id}-result")), result)
            })
        });
        tasks.into_iter().try_for_each(|task| task.join().unwrap())
    })
}

// Only a matching marker at the receiver demonstrates delivery. A send alone
// (especially UDP), timeout, refusal or failed positive control proves no denial.
fn evidence(sender: &Sample, receiver: &Sample, allow: bool) -> &'static str {
    if receiver.receive == Outcome::WrongMarker {
        "wrong-marker"
    } else if !allow && receiver.receive == Outcome::Ok {
        "unexpected-delivery"
    } else if receiver.control != Outcome::Ok {
        "pending"
    } else if receiver.receive == Outcome::Ok && sender.send == Outcome::Ok {
        "delivered"
    } else if !allow
        && matches!(
            sender.send,
            Outcome::Error {
                code: Some(10013),
                ..
            }
        )
        && receiver.receive != Outcome::Skipped
    {
        "access-denied-signal"
    } else {
        "pending"
    }
}

struct Run {
    bits: u8,
    scratch: PathBuf,
    process: v1::MxcProcess,
    ingress_support: bool,
}

pub(super) fn sdk_error(step: &str, error: v1::Error) -> io::Error {
    // The SDK's free-form message and details can include local paths.
    io::Error::other(format!(
        "{step} {} {}",
        error.code,
        error.native_code.as_deref().unwrap_or("unknown")
    ))
}

impl Run {
    fn start(ip: Ipv4Addr, bits: u8, fail: bool) -> io::Result<Self> {
        let exe = env::current_exe()?;
        let lab = exe
            .parent()
            .and_then(Path::parent)
            .ok_or(io::ErrorKind::InvalidInput)?;
        if lab.parent() != Some(env::temp_dir().as_path())
            || !lab
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .starts_with("ForgeMCP-pc2-")
        {
            return Err(io::Error::other("temporary copy required"));
        }
        let mut nonce = [0; 16];
        forgemcp_platform::fill_secure_random(&mut nonce)?;
        let scratch = lab.join(hex::encode(nonce));
        fs::create_dir(&scratch)?;
        let policy = request(&exe, &scratch, ip, bits, fail);
        let probe = v1::probe(Some(&policy)).map_err(|e| sdk_error("probe", e))?;
        if probe.tier != Some("base-container")
            || probe.needs_dacl_augmentation != Some(false)
            || probe.error.is_some()
            || !probe.warnings.is_empty()
        {
            return Err(io::Error::other("native backend unavailable or warned"));
        }
        let ingress_support = probe
            .probes
            .base_container_supports_ingress_host_loopback_allow;
        let mut process =
            v1::spawn(policy, Default::default()).map_err(|e| sdk_error("spawn", e))?;
        drop(process.take_stdin());
        Ok(Self {
            bits,
            scratch,
            process,
            ingress_support,
        })
    }

    fn ready(&mut self) -> io::Result<bool> {
        if self
            .process
            .try_wait_detailed()
            .map_err(|e| sdk_error("ready", e))?
            .is_some()
        {
            return Err(io::Error::other("guest exited before exchange"));
        }
        for role in ROLES {
            for protocol in TRANSPORTS {
                if !self
                    .scratch
                    .join(format!("{role}-{protocol:?}-guest"))
                    .try_exists()?
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn finish(self, ip: Ipv4Addr, fail: bool) -> io::Result<(Value, bool)> {
        let mut host = Vec::new();
        let root = &self.scratch;
        if !fail {
            thread::scope(|scope| -> io::Result<()> {
                let mut tasks = Vec::new();
                for role in ROLES {
                    for protocol in TRANSPORTS {
                        tasks.push(scope.spawn(move || -> io::Result<_> {
                            let id = format!("{role}-{protocol:?}");
                            let peer: Hello = read(&root.join(format!("{id}-guest")))?;
                            let endpoint = Endpoint::open(ip, protocol)?;
                            publish(&root.join(format!("{id}-host")), endpoint.hello)?;
                            Ok((role, protocol, id, endpoint.exchange(&peer)))
                        }));
                    }
                }
                for task in tasks {
                    host.push(task.join().unwrap()?);
                }
                Ok(())
            })?;
        }
        let output = self
            .process
            .wait_with_output_detailed()
            .map_err(|e| sdk_error("wait", e))?;
        if output.outcome != WaitResult::Exited(if fail { 23 } else { 0 })
            || !output.warnings.is_empty()
            || !output.stderr.is_empty()
            || !output.stdout.is_empty()
        {
            return Err(io::Error::other(
                "unexpected guest exit, output or SDK warning",
            ));
        }
        let allow = switches(self.bits).preview().host_loopback;
        let mut observations = Vec::new();
        let mut conflict = false;
        for (role, protocol, id, host) in host {
            let guest: Sample = read(&root.join(format!("{id}-result")))?;
            let outbound = evidence(&guest, &host, allow);
            let inbound = evidence(&host, &guest, allow);
            conflict |= [outbound, inbound]
                .iter()
                .any(|s| matches!(*s, "wrong-marker" | "unexpected-delivery"));
            observations.push(json!({
                "role": role, "protocol": protocol, "host": host, "guest": guest,
                "guestToHost": outbound, "hostToGuest": inbound,
            }));
        }
        Ok((
            json!({
                "eih": format!("{:03b}", self.bits), "backend": "base-container",
                "ingressSupportReported": self.ingress_support, "expectedHostAccess": allow,
                "observations": observations,
            }),
            conflict,
        ))
    }
}

fn batch(ip: Ipv4Addr, bits: &[u8], fail: bool) -> io::Result<(Vec<Value>, bool)> {
    let mut runs = bits
        .iter()
        .map(|&b| Run::start(ip, b, fail))
        .collect::<io::Result<Vec<_>>>()?;
    if !fail {
        // No host publishes a port until all containers have actually started.
        wait_until(|| {
            let mut ready = true;
            for run in &mut runs {
                ready &= run.ready()?;
            }
            Ok(ready)
        })?;
    }
    thread::scope(|scope| {
        let tasks: Vec<_> = runs
            .into_iter()
            .map(|r| scope.spawn(move || r.finish(ip, fail)))
            .collect();
        let mut records = Vec::new();
        let mut conflict = false;
        for task in tasks {
            let (record, unexpected) = task.join().unwrap()?;
            records.push(record);
            conflict |= unexpected;
        }
        Ok((records, conflict))
    })
}

pub fn run(ip: Ipv4Addr) -> io::Result<()> {
    schedule(ip, |bits, fail| batch(ip, bits, fail))
}

fn schedule(
    ip: Ipv4Addr,
    mut execute: impl FnMut(&[u8], bool) -> io::Result<(Vec<Value>, bool)>,
) -> io::Result<()> {
    let mut failed = false;
    for candidate in 1..=7 {
        for (phase, bits, fail) in [
            ("baseline", vec![0], false),
            ("enable", vec![candidate], false),
            ("switch", vec![candidate ^ 1], false),
            ("concurrent", vec![candidate, 0], false),
            ("failure-1", vec![candidate], true),
            ("failure-2", vec![candidate], true),
            ("recovery", vec![0], false),
        ] {
            let (result, problem) = match execute(&bits, fail) {
                Ok((records, conflict)) => {
                    (json!({"runs": records, "conflict": conflict}), conflict)
                }
                Err(e) => (
                    json!({"error": e.to_string(), "code": e.raw_os_error()}),
                    true,
                ),
            };
            println!(
                "{}",
                json!({
                    "candidate": format!("{candidate:03b}"), "phase": phase, "result": result,
                    "address": if ip.is_loopback() { "loopback" } else { "local-interface" },
                    "matrixStatus": "pending"
                })
            );
            if problem && matches!(phase, "baseline" | "recovery") {
                return Err(io::Error::other("PC2 offline baseline or recovery failed"));
            }
            failed |= problem;
        }
    }
    if failed {
        return Err(io::Error::other(
            "PC2 incomplete run or conflicting observations",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use NetworkAction::{Allow, Deny};

    #[test]
    fn schedule_stops_on_bad_baselines_and_recovers_after_candidate_errors() {
        let mut attempts = Vec::new();
        let result = schedule(Ipv4Addr::LOCALHOST, |bits, _| {
            attempts.push(bits.to_vec());
            Err(io::ErrorKind::TimedOut.into())
        });
        assert!(result.is_err());
        assert_eq!(attempts, [vec![0]]);

        let mut attempts = Vec::new();
        let result = schedule(Ipv4Addr::LOCALHOST, |bits, fail| {
            attempts.push((bits.to_vec(), fail));
            if attempts.len() == 2 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok((vec![], attempts.len() == 7))
        });
        assert!(result.is_err());
        assert_eq!(
            attempts,
            [
                (vec![0], false),
                (vec![1], false),
                (vec![0], false),
                (vec![1, 0], false),
                (vec![1], true),
                (vec![1], true),
                (vec![0], false),
            ]
        );
    }

    #[test]
    fn all_eight_requests_are_explicit_native_direct_policies() {
        for (bits, e, i, h) in [
            (0, Deny, Deny, Deny),
            (1, Deny, Deny, Allow),
            (2, Deny, Allow, Deny),
            (3, Deny, Allow, Allow),
            (4, Allow, Deny, Deny),
            (5, Allow, Deny, Allow),
            (6, Allow, Allow, Deny),
            (7, Allow, Allow, Allow),
        ] {
            let exe = Path::new(r"C:\sample project\pc2-network.exe");
            let scratch = Path::new(r"C:\scratch");
            let policy = request(exe, scratch, Ipv4Addr::LOCALHOST, bits, false);
            assert_eq!(
                policy.command,
                r#""C:\sample project\pc2-network.exe" --parent 127.0.0.1"#
            );
            assert_eq!(policy.working_directory.as_deref(), scratch.to_str());
            let fs = policy.filesystem.unwrap();
            assert_eq!(fs.readonly_paths, [r"C:\sample project"]);
            assert_eq!(fs.readwrite_paths, [r"C:\scratch"]);
            let Containment::ProcessContainer(config) = policy.containment else {
                panic!("expected ProcessContainer");
            };
            assert!(!config.learning_mode && config.capabilities.is_empty());
            assert!(config.capture_denials.is_none() && config.network.is_none());
            let network = policy.network.unwrap();
            let egress = network.egress.unwrap();
            let ingress = network.ingress.unwrap();
            assert!(network.runtime_config.is_none());
            assert!(egress.allow.is_none() && egress.deny.is_none());
            assert_eq!(egress.default, Some(e));
            assert_eq!(ingress.default, Some(i));
            assert_eq!(ingress.host_loopback, Some(h));
        }
    }

    #[test]
    fn a_timeout_or_missing_control_never_proves_isolation() {
        let mut sender = Sample {
            port: Some(1),
            control: Outcome::Ok,
            send: Outcome::Ok,
            receive: Outcome::Skipped,
        };
        let mut receiver = Sample {
            port: Some(2),
            control: Outcome::Ok,
            send: Outcome::Skipped,
            receive: Err(io::ErrorKind::TimedOut.into()).into(),
        };
        assert_eq!(evidence(&sender, &receiver, false), "pending");
        sender.send = Err(io::Error::from_raw_os_error(10013)).into();
        assert_eq!(evidence(&sender, &receiver, false), "access-denied-signal");
        assert_eq!(evidence(&sender, &receiver, true), "pending");
        receiver.control = Outcome::Skipped;
        assert_eq!(evidence(&sender, &receiver, false), "pending");
        receiver.receive = Outcome::Ok;
        assert_eq!(evidence(&sender, &receiver, false), "unexpected-delivery");
        assert_eq!(evidence(&sender, &receiver, true), "pending");
        receiver.control = Outcome::Ok;
        sender.send = Outcome::Ok;
        assert_eq!(evidence(&sender, &receiver, true), "delivered");
        receiver.receive = Outcome::WrongMarker;
        assert_eq!(evidence(&sender, &receiver, true), "wrong-marker");
    }
}

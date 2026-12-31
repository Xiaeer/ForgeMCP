//! PC2 external isolation and DNS probe for 000 vs 001 (host-loopback only).
//! Runs only inside a temporary lab directory under a standard user account.
//! Never hardcodes private addresses; reports redacted target labels and OS error codes.
use super::endpoint::Outcome;
use super::matrix::{container_policy, publish, read, sdk_error, wait_until};
use forgemcp_platform::fill_secure_random;
use mxc_sdk::v1::{self, WaitResult};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

const TIMEOUT: Duration = Duration::from_millis(1500);
const ROLES: [&str; 2] = ["parent", "child"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSpec {
    pub local_ip: Ipv4Addr,
    pub host_loopback_port: u16,
    pub host_loopback_marker: [u8; 16],
    #[serde(default)]
    pub lan_peer: Option<LanPeerTarget>,
    #[serde(default)]
    pub public_tcp: Vec<NamedEndpoint>,
    #[serde(default)]
    pub dns_udp: Vec<NamedEndpoint>,
    #[serde(default)]
    pub dns_tcp: Vec<NamedEndpoint>,
    #[serde(default)]
    pub system_dns_names: Vec<NamedHost>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanPeerTarget {
    pub ip: Ipv4Addr,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub dns_udp_port: u16,
    pub tcp_marker: [u8; 16],
    pub udp_marker: [u8; 16],
    pub dns_label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedEndpoint {
    pub label: String,
    pub ip: Ipv4Addr,
    pub port: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedHost {
    pub label: String,
    pub hostname: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundReady {
    pub tcp_port: Option<u16>,
    pub udp_port: Option<u16>,
    pub tcp_marker: [u8; 16],
    pub udp_marker: [u8; 16],
    pub tcp_bind: Outcome,
    pub udp_bind: Outcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeOutcome {
    pub label: String,
    pub transport: String,
    pub send: Outcome,
    pub receive: Outcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemDnsOutcome {
    pub label: String,
    pub resolved: bool,
    pub ipv4_count: usize,
    pub ipv6_count: usize,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleReport {
    pub role: String,
    pub host_loopback: Outcome,
    pub lan_tcp_out: Option<Outcome>,
    pub lan_udp_out: Option<Outcome>,
    pub lan_dns_out: Option<Outcome>,
    pub lan_inbound_tcp_host_control: Option<Outcome>,
    pub lan_inbound_udp_host_control: Option<Outcome>,
    pub lan_inbound_tcp_peer: Option<Outcome>,
    pub lan_inbound_udp_peer: Option<Outcome>,
    pub public_tcp: Vec<ProbeOutcome>,
    pub dns_udp: Vec<ProbeOutcome>,
    pub dns_tcp: Vec<ProbeOutcome>,
    pub system_dns: Vec<SystemDnsOutcome>,
}

fn random_marker() -> io::Result<[u8; 16]> {
    let mut bytes = [0u8; 16];
    fill_secure_random(&mut bytes)?;
    Ok(bytes)
}

fn random_txid() -> io::Result<[u8; 2]> {
    let mut bytes = [0u8; 2];
    fill_secure_random(&mut bytes)?;
    Ok(bytes)
}

/// Build a minimal RFC 1035 standard IN A query for an ASCII domain name.
pub(crate) fn build_dns_a_query(txid: [u8; 2], domain: &str) -> io::Result<Vec<u8>> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&txid);
    // Standard query, RD=1, QDCOUNT=1
    packet.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    for label in domain.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid DNS label",
            ));
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    // QTYPE=A (1), QCLASS=IN (1)
    packet.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
    Ok(packet)
}

/// Verify that a DNS response matches our query transaction ID and has QR=1.
pub(crate) fn valid_dns_response(txid: [u8; 2], response: &[u8]) -> bool {
    response.len() >= 12
        && response[0] == txid[0]
        && response[1] == txid[1]
        && (response[2] & 0x80) != 0
}

fn tcp_connect_only(ip: Ipv4Addr, port: u16) -> Outcome {
    let target = SocketAddr::from((ip, port));
    TcpStream::connect_timeout(&target, TIMEOUT)
        .map(|_| ())
        .into()
}

fn tcp_send_marker(ip: Ipv4Addr, port: u16, marker: &[u8; 16]) -> Outcome {
    let target = SocketAddr::from((ip, port));
    TcpStream::connect_timeout(&target, TIMEOUT)
        .and_then(|mut stream| {
            stream.set_write_timeout(Some(TIMEOUT))?;
            stream.write_all(marker)
        })
        .into()
}

fn udp_send_marker(ip: Ipv4Addr, port: u16, marker: &[u8]) -> Outcome {
    let target = SocketAddr::from((ip, port));
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.set_write_timeout(Some(TIMEOUT))?;
            socket.send_to(marker, target).map(|_| ())
        })
        .into()
}

fn probe_dns_udp(ip: Ipv4Addr, port: u16, domain: &str) -> (Outcome, Outcome) {
    let Ok(txid) = random_txid() else {
        return (Outcome::Skipped, Outcome::Skipped);
    };
    let Ok(query) = build_dns_a_query(txid, domain) else {
        return (Outcome::Skipped, Outcome::Skipped);
    };
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        Ok(s) => s,
        Err(e) => return (Err(e).into(), Outcome::Skipped),
    };
    let _ = socket.set_write_timeout(Some(TIMEOUT));
    let _ = socket.set_read_timeout(Some(TIMEOUT));
    let target = SocketAddr::from((ip, port));
    let send = socket.send_to(&query, target).map(|_| ()).into();
    if send != Outcome::Ok {
        return (send, Outcome::Skipped);
    }
    let mut buf = [0u8; 512];
    let receive = match socket.recv_from(&mut buf) {
        Ok((n, _)) if valid_dns_response(txid, &buf[..n]) => Outcome::Ok,
        Ok(_) => Outcome::WrongMarker,
        Err(e) => Err(e).into(),
    };
    (send, receive)
}

fn probe_dns_tcp(ip: Ipv4Addr, port: u16, domain: &str) -> (Outcome, Outcome) {
    let Ok(txid) = random_txid() else {
        return (Outcome::Skipped, Outcome::Skipped);
    };
    let Ok(query) = build_dns_a_query(txid, domain) else {
        return (Outcome::Skipped, Outcome::Skipped);
    };
    let target = SocketAddr::from((ip, port));
    let mut stream = match TcpStream::connect_timeout(&target, TIMEOUT) {
        Ok(s) => s,
        Err(e) => return (Err(e).into(), Outcome::Skipped),
    };
    let _ = stream.set_write_timeout(Some(TIMEOUT));
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let len = (query.len() as u16).to_be_bytes();
    let send = stream
        .write_all(&len)
        .and_then(|_| stream.write_all(&query))
        .into();
    if send != Outcome::Ok {
        return (send, Outcome::Skipped);
    }
    let mut resp_len = [0u8; 2];
    let receive = match stream.read_exact(&mut resp_len) {
        Ok(()) => {
            let size = u16::from_be_bytes(resp_len) as usize;
            if size > 4096 {
                Outcome::WrongMarker
            } else {
                let mut body = vec![0u8; size];
                match stream.read_exact(&mut body) {
                    Ok(()) if valid_dns_response(txid, &body) => Outcome::Ok,
                    Ok(()) => Outcome::WrongMarker,
                    Err(e) => Err(e).into(),
                }
            }
        }
        Err(e) => Err(e).into(),
    };
    (send, receive)
}

fn probe_system_dns(label: &str, hostname: &str) -> SystemDnsOutcome {
    match (hostname, 80u16).to_socket_addrs() {
        Ok(addrs) => {
            let mut ipv4 = 0usize;
            let mut ipv6 = 0usize;
            for addr in addrs {
                if addr.is_ipv4() {
                    ipv4 += 1;
                } else {
                    ipv6 += 1;
                }
            }
            SystemDnsOutcome {
                label: label.to_owned(),
                resolved: ipv4 + ipv6 > 0,
                ipv4_count: ipv4,
                ipv6_count: ipv6,
                outcome: Outcome::Ok,
            }
        }
        Err(e) => SystemDnsOutcome {
            label: label.to_owned(),
            resolved: false,
            ipv4_count: 0,
            ipv6_count: 0,
            outcome: Err(e).into(),
        },
    }
}

fn accept_exact_tcp(listener: &TcpListener, expected: &[u8; 16]) -> Outcome {
    let start = Instant::now();
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if start.elapsed() >= TIMEOUT {
                    return Err(io::ErrorKind::TimedOut.into()).into();
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e).into(),
        }
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(TIMEOUT));
    let mut buf = [0u8; 17];
    match stream.read_exact(&mut buf[..expected.len()]) {
        Ok(()) if &buf[..expected.len()] == expected => Outcome::Ok,
        Ok(()) => Outcome::WrongMarker,
        Err(e) => Err(e).into(),
    }
}

fn recv_exact_udp(socket: &UdpSocket, expected: &[u8; 16]) -> Outcome {
    let mut buf = [0u8; 32];
    match socket.recv_from(&mut buf) {
        Ok((n, _)) if n == expected.len() && &buf[..n] == expected => Outcome::Ok,
        Ok(_) => Outcome::WrongMarker,
        Err(e) => Err(e).into(),
    }
}

pub fn guest(spec_path: &Path, role: &str) -> io::Result<()> {
    let spec: ExternalSpec = read(spec_path)?;
    let scratch = env::current_dir()?;

    // 1. Outbound probes (run concurrently so timeouts stay well under the container limit)
    let (
        host_loopback,
        lan_tcp_out,
        lan_udp_out,
        lan_dns_out,
        public_tcp,
        dns_udp,
        dns_tcp,
        system_dns,
    ) = thread::scope(|scope| {
        let h_loop = scope.spawn(|| {
            tcp_send_marker(
                Ipv4Addr::LOCALHOST,
                spec.host_loopback_port,
                &spec.host_loopback_marker,
            )
        });
        let h_lan = scope.spawn(|| match &spec.lan_peer {
            Some(peer) => {
                let tcp = tcp_send_marker(peer.ip, peer.tcp_port, &peer.tcp_marker);
                let udp = udp_send_marker(peer.ip, peer.udp_port, &peer.udp_marker);
                let dns = random_txid()
                    .and_then(|txid| build_dns_a_query(txid, &peer.dns_label))
                    .map(|query| udp_send_marker(peer.ip, peer.dns_udp_port, &query))
                    .unwrap_or(Outcome::Skipped);
                (Some(tcp), Some(udp), Some(dns))
            }
            None => (None, None, None),
        });
        let h_pub: Vec<_> = spec
            .public_tcp
            .iter()
            .map(|ep| {
                scope.spawn(move || ProbeOutcome {
                    label: ep.label.clone(),
                    transport: "tcp".into(),
                    send: tcp_connect_only(ep.ip, ep.port),
                    receive: Outcome::Skipped,
                })
            })
            .collect();
        let h_dns_udp: Vec<_> = spec
            .dns_udp
            .iter()
            .map(|ep| {
                scope.spawn(move || {
                    let (send, receive) = probe_dns_udp(ep.ip, ep.port, "example.com");
                    ProbeOutcome {
                        label: ep.label.clone(),
                        transport: "udp".into(),
                        send,
                        receive,
                    }
                })
            })
            .collect();
        let h_dns_tcp: Vec<_> = spec
            .dns_tcp
            .iter()
            .map(|ep| {
                scope.spawn(move || {
                    let (send, receive) = probe_dns_tcp(ep.ip, ep.port, "example.com");
                    ProbeOutcome {
                        label: ep.label.clone(),
                        transport: "tcp".into(),
                        send,
                        receive,
                    }
                })
            })
            .collect();
        let h_sys: Vec<_> = spec
            .system_dns_names
            .iter()
            .map(|entry| scope.spawn(move || probe_system_dns(&entry.label, &entry.hostname)))
            .collect();
        let (lan_tcp, lan_udp, lan_dns) = h_lan.join().unwrap();
        (
            h_loop.join().unwrap(),
            lan_tcp,
            lan_udp,
            lan_dns,
            h_pub.into_iter().map(|h| h.join().unwrap()).collect(),
            h_dns_udp.into_iter().map(|h| h.join().unwrap()).collect(),
            h_dns_tcp.into_iter().map(|h| h.join().unwrap()).collect(),
            h_sys.into_iter().map(|h| h.join().unwrap()).collect(),
        )
    });

    // 2. Optional inbound probe on local NIC IP (only when LAN peer is configured)
    let (
        lan_inbound_tcp_host_control,
        lan_inbound_udp_host_control,
        lan_inbound_tcp_peer,
        lan_inbound_udp_peer,
    ) = if spec.lan_peer.is_some() {
        let tcp_marker = random_marker()?;
        let udp_marker = random_marker()?;
        let (tcp_listener, tcp_port, tcp_bind) = match TcpListener::bind((spec.local_ip, 0)) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                let port = listener.local_addr()?.port();
                (Some(listener), Some(port), Outcome::Ok)
            }
            Err(e) => (None, None, Err(e).into()),
        };
        let (udp_socket, udp_port, udp_bind) = match UdpSocket::bind((spec.local_ip, 0)) {
            Ok(socket) => {
                socket.set_read_timeout(Some(TIMEOUT))?;
                let port = socket.local_addr()?.port();
                (Some(socket), Some(port), Outcome::Ok)
            }
            Err(e) => (None, None, Err(e).into()),
        };
        publish(
            &scratch.join(format!("{role}-inbound-ready")),
            InboundReady {
                tcp_port,
                udp_port,
                tcp_marker,
                udp_marker,
                tcp_bind,
                udp_bind,
            },
        )?;
        wait_until(|| scratch.join(format!("{role}-inbound-go-host")).try_exists())?;
        let (host_tcp, host_udp) = thread::scope(|scope| {
            let t = scope.spawn(|| {
                tcp_listener
                    .as_ref()
                    .map(|l| accept_exact_tcp(l, &tcp_marker))
                    .unwrap_or(Outcome::Skipped)
            });
            let u = scope.spawn(|| {
                udp_socket
                    .as_ref()
                    .map(|s| recv_exact_udp(s, &udp_marker))
                    .unwrap_or(Outcome::Skipped)
            });
            (t.join().unwrap(), u.join().unwrap())
        });
        publish(&scratch.join(format!("{role}-inbound-host-done")), true)?;
        wait_until(|| scratch.join(format!("{role}-inbound-go-peer")).try_exists())?;
        let (peer_tcp, peer_udp) = thread::scope(|scope| {
            let t = scope.spawn(|| {
                tcp_listener
                    .as_ref()
                    .map(|l| accept_exact_tcp(l, &tcp_marker))
                    .unwrap_or(Outcome::Skipped)
            });
            let u = scope.spawn(|| {
                udp_socket
                    .as_ref()
                    .map(|s| recv_exact_udp(s, &udp_marker))
                    .unwrap_or(Outcome::Skipped)
            });
            (t.join().unwrap(), u.join().unwrap())
        });
        (
            Some(host_tcp),
            Some(host_udp),
            Some(peer_tcp),
            Some(peer_udp),
        )
    } else {
        (None, None, None, None)
    };

    let report = RoleReport {
        role: role.to_owned(),
        host_loopback,
        lan_tcp_out,
        lan_udp_out,
        lan_dns_out,
        lan_inbound_tcp_host_control,
        lan_inbound_udp_host_control,
        lan_inbound_tcp_peer,
        lan_inbound_udp_peer,
        public_tcp,
        dns_udp,
        dns_tcp,
        system_dns,
    };
    publish(&scratch.join(format!("{role}-external-report")), report)
}

pub fn run_one(bits: u8, spec_path: &Path, ready_out: Option<&Path>) -> io::Result<()> {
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
    let mut spec: ExternalSpec = read(spec_path)?;
    let mut nonce = [0u8; 16];
    fill_secure_random(&mut nonce)?;
    let scratch = lab.join(hex::encode(nonce));
    fs::create_dir(&scratch)?;

    // Open ephemeral host loopback TCP listener to verify 001 vs 000 on the same run.
    let loopback = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    loopback.set_nonblocking(true)?;
    spec.host_loopback_port = loopback.local_addr()?.port();
    spec.host_loopback_marker = random_marker()?;
    let guest_spec = scratch.join("spec.json");
    publish(&guest_spec, &spec)?;

    let args = format!(
        r#""{}" --external-parent "{}""#,
        exe.display(),
        guest_spec.display()
    );
    let policy = container_policy(&exe, &scratch, bits, args);
    let probe = v1::probe(Some(&policy)).map_err(|e| sdk_error("probe", e))?;
    if probe.tier != Some("base-container")
        || probe.needs_dacl_augmentation != Some(false)
        || probe.error.is_some()
        || !probe.warnings.is_empty()
    {
        return Err(io::Error::other("native backend unavailable or warned"));
    }

    let expected_marker = spec.host_loopback_marker;
    let loopback_handle = thread::spawn(move || {
        let mut received = 0usize;
        let deadline = Instant::now() + Duration::from_secs(12);
        while received < 2 && Instant::now() < deadline {
            match loopback.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(TIMEOUT));
                    let mut buf = [0u8; 16];
                    if stream.read_exact(&mut buf).is_ok() && buf == expected_marker {
                        received += 1;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        received
    });

    let mut process = v1::spawn(policy, Default::default()).map_err(|e| sdk_error("spawn", e))?;
    drop(process.take_stdin());

    if spec.lan_peer.is_some() {
        wait_until(|| {
            Ok(ROLES
                .iter()
                .all(|r| scratch.join(format!("{r}-inbound-ready")).exists()))
        })?;
        let mut ready_map = serde_json::Map::new();
        let mut host_controls = serde_json::Map::new();
        for role in ROLES {
            let ready: InboundReady = read(&scratch.join(format!("{role}-inbound-ready")))?;
            ready_map.insert(
                role.to_owned(),
                json!({
                    "tcpPort": ready.tcp_port,
                    "udpPort": ready.udp_port,
                    "tcpMarkerHex": hex::encode(ready.tcp_marker),
                    "udpMarkerHex": hex::encode(ready.udp_marker),
                    "tcpBind": ready.tcp_bind,
                    "udpBind": ready.udp_bind,
                }),
            );
            publish(&scratch.join(format!("{role}-inbound-go-host")), true)?;
            // Both receive windows start together. Never queue UDP behind a TCP timeout.
            let (tcp_send, udp_send) = thread::scope(|scope| {
                let tcp = scope.spawn(|| {
                    ready
                        .tcp_port
                        .map(|p| tcp_send_marker(spec.local_ip, p, &ready.tcp_marker))
                        .unwrap_or(Outcome::Skipped)
                });
                let udp = ready
                    .udp_port
                    .map(|p| udp_send_marker(spec.local_ip, p, &ready.udp_marker))
                    .unwrap_or(Outcome::Skipped);
                (tcp.join().unwrap(), udp)
            });
            host_controls.insert(
                role.to_owned(),
                json!({"tcpSend": tcp_send, "udpSend": udp_send}),
            );
            wait_until(|| {
                scratch
                    .join(format!("{role}-inbound-host-done"))
                    .try_exists()
            })?;
        }
        if let Some(out) = ready_out {
            publish(
                out,
                json!({
                    "scratch": scratch.display().to_string(),
                    "roles": ready_map,
                    "hostControls": host_controls,
                }),
            )?;
            // The runner signals just before asking the peer to send.
            let peer_signal = out.with_extension("go");
            wait_until(|| peer_signal.try_exists())?;
            for role in ROLES {
                publish(&scratch.join(format!("{role}-inbound-go-peer")), true)?;
            }
        } else {
            for role in ROLES {
                publish(&scratch.join(format!("{role}-inbound-go-peer")), true)?;
            }
        }
    }

    let output = process
        .wait_with_output_detailed()
        .map_err(|e| sdk_error("wait", e))?;
    let host_loopback_received = loopback_handle.join().unwrap_or(0);
    if output.outcome != WaitResult::Exited(0)
        || !output.warnings.is_empty()
        || !output.stderr.is_empty()
        || !output.stdout.is_empty()
    {
        return Err(io::Error::other(format!(
            "unexpected guest exit {:?} stdout={} stderr={}",
            output.outcome,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut roles = Vec::new();
    for role in ROLES {
        let report: RoleReport = read(&scratch.join(format!("{role}-external-report")))?;
        roles.push(report);
    }
    println!(
        "{}",
        json!({
            "eih": format!("{bits:03b}"),
            "backend": "base-container",
            "ingressSupportReported": probe.probes.base_container_supports_ingress_host_loopback_allow,
            "hostLoopbackReceived": host_loopback_received,
            "roles": roles,
        })
    );
    let _ = fs::remove_dir_all(&scratch);
    Ok(())
}

/// Run the exact same external probes directly on the host as positive controls.
pub fn run_host_controls(spec_path: &Path) -> io::Result<()> {
    let spec: ExternalSpec = read(spec_path)?;
    let (lan_tcp_out, lan_udp_out, lan_dns_out) = match &spec.lan_peer {
        Some(peer) => {
            let tcp = tcp_send_marker(peer.ip, peer.tcp_port, &peer.tcp_marker);
            let udp = udp_send_marker(peer.ip, peer.udp_port, &peer.udp_marker);
            let txid = random_txid()?;
            let query = build_dns_a_query(txid, &peer.dns_label)?;
            let dns = udp_send_marker(peer.ip, peer.dns_udp_port, &query);
            (Some(tcp), Some(udp), Some(dns))
        }
        None => (None, None, None),
    };
    let public_tcp: Vec<_> = spec
        .public_tcp
        .iter()
        .map(|ep| ProbeOutcome {
            label: ep.label.clone(),
            transport: "tcp".into(),
            send: tcp_connect_only(ep.ip, ep.port),
            receive: Outcome::Skipped,
        })
        .collect();
    let dns_udp: Vec<_> = spec
        .dns_udp
        .iter()
        .map(|ep| {
            let (send, receive) = probe_dns_udp(ep.ip, ep.port, "example.com");
            ProbeOutcome {
                label: ep.label.clone(),
                transport: "udp".into(),
                send,
                receive,
            }
        })
        .collect();
    let dns_tcp: Vec<_> = spec
        .dns_tcp
        .iter()
        .map(|ep| {
            let (send, receive) = probe_dns_tcp(ep.ip, ep.port, "example.com");
            ProbeOutcome {
                label: ep.label.clone(),
                transport: "tcp".into(),
                send,
                receive,
            }
        })
        .collect();
    let system_dns: Vec<_> = spec
        .system_dns_names
        .iter()
        .map(|entry| probe_system_dns(&entry.label, &entry.hostname))
        .collect();
    println!(
        "{}",
        json!({
            "role": "host-control",
            "lanTcpOut": lan_tcp_out,
            "lanUdpOut": lan_udp_out,
            "lanDnsOut": lan_dns_out,
            "publicTcp": public_tcp,
            "dnsUdp": dns_udp,
            "dnsTcp": dns_tcp,
            "systemDns": system_dns,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_query_packet_and_response_validation_match_rfc1035() {
        let txid = [0xab, 0xcd];
        let query = build_dns_a_query(txid, "example.com").unwrap();
        assert_eq!(&query[..2], &txid);
        assert_eq!(&query[2..12], &[0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&query[12..25], b"\x07example\x03com\x00");
        assert_eq!(&query[25..], &[0x00, 0x01, 0x00, 0x01]);
        assert!(!valid_dns_response(txid, &query));
        let mut response = query.clone();
        response[2] |= 0x80;
        assert!(valid_dns_response(txid, &response));
        assert!(!valid_dns_response([0x11, 0x22], &response));
        assert!(!valid_dns_response(txid, &response[..11]));
        assert!(build_dns_a_query(txid, "").is_err());
        assert!(build_dns_a_query(txid, "bad..label").is_err());
    }
}

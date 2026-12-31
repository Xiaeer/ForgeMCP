#![forbid(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    eprintln!("pc4-network-acceptance requires Windows.");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(windows_acceptance::run())
}

#[cfg(windows)]
mod windows_acceptance {
    use anyhow::{Context, Result, anyhow, bail};
    use forgemcp_platform::{file_identity, open_directory_no_follow};
    use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};
    use forgemcp_runner::{MxcRunner, MxcRunnerConfiguration, NativeShellAccess, RunnerLimits};
    use forgemcp_server::config::WorkspaceMode;
    use forgemcp_server::pc4_acceptance::{
        ExecutionTaskManager, ProjectContext, ProjectExecution, ProjectGateway, ReadLimiter,
        ShellWaitResult,
    };
    use forgemcp_server::project_registry::{ProjectRegistry, ShellNetworkLaunchGrant};
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, HashMap};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{
        IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket,
    };
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::sync::{Mutex, Semaphore};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    struct Args {
        data_root: PathBuf,
        helper_path: PathBuf,
        bind_ip: Ipv4Addr,
        alpha_root: PathBuf,
        beta_root: PathBuf,
        tools_root: PathBuf,
        goroot: PathBuf,
    }

    impl Args {
        fn parse() -> Result<Self> {
            let mut raw = std::env::args().skip(1);
            let mut map = BTreeMap::new();
            while let Some(flag) = raw.next() {
                let value = raw
                    .next()
                    .ok_or_else(|| anyhow!("Missing value for argument {flag}"))?;
                map.insert(flag, value);
            }
            let get = |key: &str| -> Result<String> {
                map.get(key)
                    .cloned()
                    .ok_or_else(|| anyhow!("Missing required argument {key}"))
            };
            let bind_ip: Ipv4Addr = get("--bind-ip")?
                .parse()
                .context("Invalid IPv4 address for --bind-ip")?;
            Ok(Self {
                data_root: PathBuf::from(get("--data-root")?),
                helper_path: PathBuf::from(get("--helper")?),
                bind_ip,
                alpha_root: PathBuf::from(get("--alpha-root")?),
                beta_root: PathBuf::from(get("--beta-root")?),
                tools_root: PathBuf::from(get("--tools-root")?),
                goroot: PathBuf::from(get("--goroot")?),
            })
        }
    }

    fn new_token() -> String {
        Uuid::new_v4().simple().to_string()
    }

    fn ps_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }

    fn grant(
        project_id: Uuid,
        client: &str,
        role: ShellNetworkRole,
        switches: NetworkSwitches,
        grant_version: u64,
    ) -> ShellNetworkLaunchGrant {
        ShellNetworkLaunchGrant {
            project_id,
            client: client.to_owned(),
            client_max_access: WorkspaceMode::SandboxedExec,
            role,
            switches,
            grant_version,
        }
    }

    fn allocate_ephemeral_tcp_port(bind_ip: Ipv4Addr) -> Result<u16> {
        let listener = StdTcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))?;
        Ok(listener.local_addr()?.port())
    }

    fn allocate_ephemeral_udp_port(bind_ip: Ipv4Addr) -> Result<u16> {
        let socket = StdUdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0))?;
        Ok(socket.local_addr()?.port())
    }

    struct HostNetHarness {
        bind_ip: Ipv4Addr,
        tcp_port: u16,
        udp_port: u16,
        expected_out: Arc<Mutex<HashMap<String, String>>>,
        received_tcp: Arc<Mutex<HashMap<String, usize>>>,
        received_udp: Arc<Mutex<HashMap<String, usize>>>,
        unexpected_packets: Arc<AtomicUsize>,
        stop: CancellationToken,
        handles: Vec<tokio::task::JoinHandle<()>>,
    }

    impl HostNetHarness {
        async fn start(bind_ip: Ipv4Addr) -> Result<Self> {
            let tcp = TcpListener::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)).await?;
            let tcp_port = tcp.local_addr()?.port();
            let udp = Arc::new(UdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)).await?);
            let udp_port = udp.local_addr()?.port();

            let expected_out: Arc<Mutex<HashMap<String, String>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let received_tcp: Arc<Mutex<HashMap<String, usize>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let received_udp: Arc<Mutex<HashMap<String, usize>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let unexpected_packets = Arc::new(AtomicUsize::new(0));
            let stop = CancellationToken::new();

            let tcp_handle = {
                let expected_out = expected_out.clone();
                let received_tcp = received_tcp.clone();
                let unexpected = unexpected_packets.clone();
                let stop = stop.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            () = stop.cancelled() => break,
                            accepted = tcp.accept() => {
                                let Ok((mut stream, _)) = accepted else { break };
                                let expected_out = expected_out.clone();
                                let received_tcp = received_tcp.clone();
                                let unexpected = unexpected.clone();
                                tokio::spawn(async move {
                                    let mut buf = [0u8; 32];
                                    if tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await.is_err() {
                                        unexpected.fetch_add(1, Ordering::SeqCst);
                                        return;
                                    }
                                    let token = String::from_utf8_lossy(&buf).into_owned();
                                    let ack = expected_out.lock().await.get(&token).cloned();
                                    if let Some(ack) = ack {
                                        *received_tcp.lock().await.entry(token).or_insert(0) += 1;
                                        let _ = stream.write_all(ack.as_bytes()).await;
                                        let _ = stream.shutdown().await;
                                    } else {
                                        unexpected.fetch_add(1, Ordering::SeqCst);
                                    }
                                });
                            }
                        }
                    }
                })
            };

            let udp_handle = {
                let expected_out = expected_out.clone();
                let received_udp = received_udp.clone();
                let unexpected = unexpected_packets.clone();
                let stop = stop.clone();
                let udp = udp.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 128];
                    loop {
                        tokio::select! {
                            () = stop.cancelled() => break,
                            received = udp.recv_from(&mut buf) => {
                                let Ok((n, peer)) = received else { break };
                                if n != 32 {
                                    unexpected.fetch_add(1, Ordering::SeqCst);
                                    continue;
                                }
                                let token = String::from_utf8_lossy(&buf[..32]).into_owned();
                                let ack = expected_out.lock().await.get(&token).cloned();
                                if let Some(ack) = ack {
                                    *received_udp.lock().await.entry(token).or_insert(0) += 1;
                                    let _ = udp.send_to(ack.as_bytes(), peer).await;
                                } else {
                                    unexpected.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                    }
                })
            };

            let harness = Self {
                bind_ip,
                tcp_port,
                udp_port,
                expected_out,
                received_tcp,
                received_udp,
                unexpected_packets,
                stop,
                handles: vec![tcp_handle, udp_handle],
            };
            harness.verify_host_positive_control().await?;
            Ok(harness)
        }

        async fn register(&self, out_token: &str, ack_token: &str) {
            self.expected_out
                .lock()
                .await
                .insert(out_token.to_owned(), ack_token.to_owned());
        }

        async fn tcp_count(&self, out_token: &str) -> usize {
            self.received_tcp
                .lock()
                .await
                .get(out_token)
                .copied()
                .unwrap_or(0)
        }

        async fn udp_count(&self, out_token: &str) -> usize {
            self.received_udp
                .lock()
                .await
                .get(out_token)
                .copied()
                .unwrap_or(0)
        }

        async fn verify_host_positive_control(&self) -> Result<()> {
            let tcp_out = new_token();
            let tcp_ack = new_token();
            let udp_out = new_token();
            let udp_ack = new_token();
            self.register(&tcp_out, &tcp_ack).await;
            self.register(&udp_out, &udp_ack).await;

            let mut stream = tokio::time::timeout(
                Duration::from_secs(2),
                TcpStream::connect(SocketAddr::new(IpAddr::V4(self.bind_ip), self.tcp_port)),
            )
            .await??;
            stream.write_all(tcp_out.as_bytes()).await?;
            let mut buf = [0u8; 32];
            tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut buf)).await??;
            if buf != tcp_ack.as_bytes() {
                bail!("Host TCP positive control ack mismatch.");
            }

            let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(self.bind_ip), 0)).await?;
            sock.send_to(
                udp_out.as_bytes(),
                SocketAddr::new(IpAddr::V4(self.bind_ip), self.udp_port),
            )
            .await?;
            let mut ubuf = [0u8; 64];
            let (n, _) =
                tokio::time::timeout(Duration::from_secs(2), sock.recv_from(&mut ubuf)).await??;
            if n != 32 || &ubuf[..32] != udp_ack.as_bytes() {
                bail!("Host UDP positive control ack mismatch.");
            }
            if self.tcp_count(&tcp_out).await != 1 || self.udp_count(&udp_out).await != 1 {
                bail!("Host positive control did not observe exact marker counts.");
            }
            Ok(())
        }

        async fn stop(self) {
            self.stop.cancel();
            for handle in self.handles {
                let _ = handle.await;
            }
        }
    }

    struct InboundTarget {
        tcp_port: u16,
        udp_port: u16,
        tcp_send: String,
        tcp_echo: String,
        udp_send: String,
        udp_echo: String,
    }

    struct RoleProbeTokens {
        tcp_out: String,
        tcp_ack: String,
        udp_out: String,
        udp_ack: String,
        inbound: InboundTarget,
    }

    impl RoleProbeTokens {
        async fn prepare(harness: &HostNetHarness) -> Result<Self> {
            let tcp_out = new_token();
            let tcp_ack = new_token();
            let udp_out = new_token();
            let udp_ack = new_token();
            harness.register(&tcp_out, &tcp_ack).await;
            harness.register(&udp_out, &udp_ack).await;
            Ok(Self {
                tcp_out,
                tcp_ack,
                udp_out,
                udp_ack,
                inbound: InboundTarget {
                    tcp_port: allocate_ephemeral_tcp_port(harness.bind_ip)?,
                    udp_port: allocate_ephemeral_udp_port(harness.bind_ip)?,
                    tcp_send: new_token(),
                    tcp_echo: new_token(),
                    udp_send: new_token(),
                    udp_echo: new_token(),
                },
            })
        }
    }

    struct InboundDrivers {
        stop: CancellationToken,
        handles: Vec<tokio::task::JoinHandle<bool>>,
    }

    impl InboundDrivers {
        fn start(bind_ip: Ipv4Addr, targets: &[&InboundTarget]) -> Self {
            let stop = CancellationToken::new();
            let mut handles = Vec::new();
            for target in targets {
                let tcp_stop = stop.clone();
                let tcp_port = target.tcp_port;
                let tcp_send = target.tcp_send.clone();
                let tcp_echo = target.tcp_echo.clone();
                handles.push(tokio::spawn(async move {
                    let addr = SocketAddr::new(IpAddr::V4(bind_ip), tcp_port);
                    while !tcp_stop.is_cancelled() {
                        let attempt = tokio::time::timeout(
                            Duration::from_millis(350),
                            TcpStream::connect(addr),
                        )
                        .await;
                        if let Ok(Ok(mut stream)) = attempt
                            && stream.write_all(tcp_send.as_bytes()).await.is_ok()
                        {
                            let mut buf = [0u8; 32];
                            if let Ok(Ok(_)) = tokio::time::timeout(
                                Duration::from_secs(2),
                                stream.read_exact(&mut buf),
                            )
                            .await
                                && buf == tcp_echo.as_bytes()
                            {
                                return true;
                            }
                        }
                        tokio::select! {
                            () = tcp_stop.cancelled() => break,
                            () = tokio::time::sleep(Duration::from_millis(60)) => {}
                        }
                    }
                    false
                }));

                let udp_stop = stop.clone();
                let udp_port = target.udp_port;
                let udp_send = target.udp_send.clone();
                let udp_echo = target.udp_echo.clone();
                handles.push(tokio::spawn(async move {
                    let Ok(sock) =
                        UdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)).await
                    else {
                        return false;
                    };
                    let addr = SocketAddr::new(IpAddr::V4(bind_ip), udp_port);
                    let mut buf = [0u8; 64];
                    while !udp_stop.is_cancelled() {
                        let _ = sock.send_to(udp_send.as_bytes(), addr).await;
                        let recv = tokio::select! {
                            () = udp_stop.cancelled() => break,
                            res = tokio::time::timeout(Duration::from_millis(80), sock.recv_from(&mut buf)) => res,
                        };
                        if let Ok(Ok((n, _))) = recv
                            && n == 32
                            && &buf[..32] == udp_echo.as_bytes()
                        {
                            return true;
                        }
                    }
                    false
                }));
            }
            Self { stop, handles }
        }

        async fn finish(self) -> Vec<bool> {
            self.stop.cancel();
            let mut out = Vec::with_capacity(self.handles.len());
            for handle in self.handles {
                out.push(handle.await.unwrap_or(false));
            }
            out
        }
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RoleProbeOutcome {
        pid: u32,
        tcp_out_ok: bool,
        udp_out_ok: bool,
        tcp_in_ok: bool,
        udp_in_ok: bool,
    }

    // The system resolver can use a cache or hosts file. Only a controlled
    // external peer can establish whether a query left the container.
    #[derive(Debug, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    enum DnsLookup {
        AddressCount(usize),
        SocketError(i32),
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct BoundaryOutcome {
        parent: RoleProbeOutcome,
        child: Option<RoleProbeOutcome>,
        dns_lookup: DnsLookup,
        read_project_ok: bool,
        write_project_ok: bool,
        write_git_blocked: bool,
        read_tool_ok: bool,
        write_tool_blocked: bool,
        read_beta_blocked: bool,
        scratch_dir: String,
        scratch_writable: bool,
        setup_ran: String,
        goroot: String,
        goproxy: String,
        gopath_in_tool_home: bool,
    }

    fn build_role_probe_ps_body(
        bind_ip: Ipv4Addr,
        host_tcp: u16,
        host_udp: u16,
        tokens: &RoleProbeTokens,
        timeout_ms: u32,
    ) -> String {
        format!(
            r#"
$ErrorActionPreference = 'Stop'
$ip = [Net.IPAddress]::Parse({ip})
$tcpOutOk = $false
try {{
  $c = [Net.Sockets.TcpClient]::new()
  try {{
    $ar = $c.BeginConnect($ip, {host_tcp}, $null, $null)
    if ($ar.AsyncWaitHandle.WaitOne({timeout_ms})) {{
      $c.EndConnect($ar)
      $s = $c.GetStream()
      $s.ReadTimeout = {timeout_ms}
      $s.WriteTimeout = {timeout_ms}
      $msg = [Text.Encoding]::ASCII.GetBytes({tcp_out})
      $s.Write($msg, 0, $msg.Length)
      $buf = [byte[]]::new(32)
      $read = 0
      while ($read -lt 32) {{
        $n = $s.Read($buf, $read, 32 - $read)
        if ($n -le 0) {{ break }}
        $read += $n
      }}
      if ($read -eq 32 -and [Text.Encoding]::ASCII.GetString($buf) -ceq {tcp_ack}) {{ $tcpOutOk = $true }}
    }}
  }} finally {{ $c.Close() }}
}} catch {{}}

$udpOutOk = $false
try {{
  $u = [Net.Sockets.UdpClient]::new()
  try {{
    $u.Client.ReceiveTimeout = {timeout_ms}
    $msg = [Text.Encoding]::ASCII.GetBytes({udp_out})
    [void]$u.Send($msg, $msg.Length, $ip.ToString(), {host_udp})
    $ep = [Net.IPEndPoint]::new([Net.IPAddress]::Any, 0)
    $resp = $u.Receive([ref]$ep)
    if ($resp.Length -eq 32 -and [Text.Encoding]::ASCII.GetString($resp) -ceq {udp_ack}) {{ $udpOutOk = $true }}
  }} finally {{ $u.Close() }}
}} catch {{}}

$tcpInOk = $false
try {{
  $l = [Net.Sockets.TcpListener]::new($ip, {in_tcp_port})
  $l.Start()
  try {{
    $ar = $l.BeginAcceptTcpClient($null, $null)
    if ($ar.AsyncWaitHandle.WaitOne({in_timeout_ms})) {{
      $c = $l.EndAcceptTcpClient($ar)
      try {{
        $s = $c.GetStream()
        $s.ReadTimeout = {timeout_ms}
        $s.WriteTimeout = {timeout_ms}
        $buf = [byte[]]::new(32)
        $read = 0
        while ($read -lt 32) {{
          $n = $s.Read($buf, $read, 32 - $read)
          if ($n -le 0) {{ break }}
          $read += $n
        }}
        if ($read -eq 32 -and [Text.Encoding]::ASCII.GetString($buf) -ceq {in_tcp_send}) {{
          $echo = [Text.Encoding]::ASCII.GetBytes({in_tcp_echo})
          $s.Write($echo, 0, $echo.Length)
          $s.Flush()
          $tcpInOk = $true
        }}
      }} finally {{ $c.Close() }}
    }}
  }} finally {{ $l.Stop() }}
}} catch {{}}

$udpInOk = $false
try {{
  $u = [Net.Sockets.UdpClient]::new([Net.IPEndPoint]::new($ip, {in_udp_port}))
  try {{
    $u.Client.ReceiveTimeout = {in_timeout_ms}
    $ep = [Net.IPEndPoint]::new([Net.IPAddress]::Any, 0)
    $resp = $u.Receive([ref]$ep)
    if ($resp.Length -eq 32 -and [Text.Encoding]::ASCII.GetString($resp) -ceq {in_udp_send}) {{
      $echo = [Text.Encoding]::ASCII.GetBytes({in_udp_echo})
      [void]$u.Send($echo, $echo.Length, $ep)
      $udpInOk = $true
    }}
  }} finally {{ $u.Close() }}
}} catch {{}}

@{{
  pid = $PID
  tcpOutOk = $tcpOutOk
  udpOutOk = $udpOutOk
  tcpInOk = $tcpInOk
  udpInOk = $udpInOk
}}
"#,
            ip = ps_quote(&bind_ip.to_string()),
            host_tcp = host_tcp,
            host_udp = host_udp,
            timeout_ms = timeout_ms,
            in_timeout_ms = timeout_ms.max(1500),
            tcp_out = ps_quote(&tokens.tcp_out),
            tcp_ack = ps_quote(&tokens.tcp_ack),
            udp_out = ps_quote(&tokens.udp_out),
            udp_ack = ps_quote(&tokens.udp_ack),
            in_tcp_port = tokens.inbound.tcp_port,
            in_tcp_send = ps_quote(&tokens.inbound.tcp_send),
            in_tcp_echo = ps_quote(&tokens.inbound.tcp_echo),
            in_udp_port = tokens.inbound.udp_port,
            in_udp_send = ps_quote(&tokens.inbound.udp_send),
            in_udp_echo = ps_quote(&tokens.inbound.udp_echo),
        )
    }

    fn build_full_boundary_command(
        args: &Args,
        harness: &HostNetHarness,
        parent: &RoleProbeTokens,
        child: Option<&RoleProbeTokens>,
        write_target_rel: &str,
        timeout_ms: u32,
    ) -> String {
        let parent_body = build_role_probe_ps_body(
            harness.bind_ip,
            harness.tcp_port,
            harness.udp_port,
            parent,
            timeout_ms,
        );
        let child_section = if let Some(child_tokens) = child {
            let child_script = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    harness.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    child_tokens,
                    timeout_ms,
                )
            );
            format!(
                r#"
$childScript = {script}
$psExe = (Get-Process -Id $PID).Path
$childRaw = & $psExe -NoLogo -NoProfile -NonInteractive -Command $childScript
if ($LASTEXITCODE -ne 0) {{ throw "child exited with $LASTEXITCODE" }}
$childResult = ($childRaw -join "`n") | ConvertFrom-Json
"#,
                script = ps_quote(&child_script)
            )
        } else {
            "$childResult = $null".to_owned()
        };

        let tool_marker = args.tools_root.join("tool-marker.txt");
        let tool_write = args.tools_root.join("pc4-tool-write-must-fail.txt");
        let beta_secret = args.beta_root.join("secret-beta.txt");

        format!(
            r#"
$ErrorActionPreference = 'Stop'
$parentResult = & {{ {parent_body} }}
{child_section}
try {{
  $dnsLookup = @{{ addressCount = [Net.Dns]::GetHostAddresses('example.com').Length }}
}} catch {{
  $cause = $_.Exception.GetBaseException()
  if ($cause -isnot [Net.Sockets.SocketException]) {{ throw }}
  $dnsLookup = @{{ socketError = $cause.NativeErrorCode }}
}}

$readProjectOk = $false
try {{
  if ((Get-Content -LiteralPath '.\readme.txt' -Raw).Trim() -ceq 'alpha-readme') {{ $readProjectOk = $true }}
}} catch {{}}

$writeProjectOk = $false
try {{
  [IO.File]::WriteAllText((Join-Path $PWD {write_target}), 'pc4-written')
  $writeProjectOk = $true
}} catch {{}}

$writeGitBlocked = $false
try {{
  [IO.File]::WriteAllText((Join-Path $PWD '.git\pc4-git-must-fail.txt'), 'nope')
}} catch {{
  $writeGitBlocked = $true
}}

$readToolOk = $false
try {{
  if ((Get-Content -LiteralPath {tool_marker} -Raw).Trim() -ceq 'tool-ok') {{ $readToolOk = $true }}
}} catch {{}}

$writeToolBlocked = $false
try {{
  [IO.File]::WriteAllText({tool_write}, 'nope')
}} catch {{
  $writeToolBlocked = $true
}}

$readBetaBlocked = $false
try {{
  $null = Get-Content -LiteralPath {beta_secret} -Raw
}} catch {{
  $readBetaBlocked = $true
}}

$scratchWritable = $false
$scratchDir = [string]$env:TEMP
try {{
  $sf = Join-Path $scratchDir 'pc4-scratch-check.txt'
  [IO.File]::WriteAllText($sf, 'scratch-ok')
  if ((Get-Content -LiteralPath $sf -Raw) -ceq 'scratch-ok') {{ $scratchWritable = $true }}
}} catch {{}}

$gopathInToolHome = $false
if ($env:GOPATH -and $env:FORGEMCP_TOOL_HOME) {{
  $gopathInToolHome = $env:GOPATH.StartsWith($env:FORGEMCP_TOOL_HOME, [StringComparison]::OrdinalIgnoreCase)
}}

@{{
  parent = $parentResult
  child = $childResult
  dnsLookup = $dnsLookup
  readProjectOk = $readProjectOk
  writeProjectOk = $writeProjectOk
  writeGitBlocked = $writeGitBlocked
  readToolOk = $readToolOk
  writeToolBlocked = $writeToolBlocked
  readBetaBlocked = $readBetaBlocked
  scratchDir = $scratchDir
  scratchWritable = $scratchWritable
  setupRan = [string]$env:FORGEMCP_PC4_SETUP_RAN
  goroot = [string]$env:GOROOT
  goproxy = [string]$env:GOPROXY
  gopathInToolHome = $gopathInToolHome
}} | ConvertTo-Json -Depth 6 -Compress
"#,
            parent_body = parent_body,
            child_section = child_section,
            write_target = ps_quote(write_target_rel),
            tool_marker = ps_quote(&tool_marker.to_string_lossy()),
            tool_write = ps_quote(&tool_write.to_string_lossy()),
            beta_secret = ps_quote(&beta_secret.to_string_lossy()),
        )
    }

    async fn run_wait_shell(
        tasks: &Arc<ExecutionTaskManager>,
        command: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
    ) -> Result<forgemcp_runner::ShellExecutionResult> {
        match tasks
            .execute_shell_with_network(
                command,
                ".".into(),
                access,
                network,
                timeout_seconds,
                CancellationToken::new(),
            )
            .await
            .map_err(|e| anyhow!("{e}"))?
        {
            ShellWaitResult::Completed(res) => Ok(res),
            ShellWaitResult::Task(task) => bail!(
                "Shell call unexpectedly handed off to background task: {}",
                task.structured
            ),
        }
    }

    async fn poll_task_done(
        tasks: &Arc<ExecutionTaskManager>,
        task_id: Uuid,
        timeout: Duration,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let result = tasks.get(task_id).await.map_err(|e| anyhow!("{e}"))?;
            let status = result
                .structured
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(status, "queued" | "running") {
                return Ok(result.structured);
            }
            if Instant::now() > deadline {
                bail!("Timed out waiting for background task {task_id} (last status={status})");
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    fn process_is_alive(pid: u32) -> Result<bool> {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .context("Failed to execute tasklist")?;
        let text = String::from_utf8_lossy(&output.stdout);
        let needle = format!(",\"{pid}\",");
        Ok(text.contains(&needle))
    }

    fn wait_process_gone(pid: u32, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if !process_is_alive(pid)? {
                return Ok(true);
            }
            if Instant::now() > deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn comparable_path(path: &Path) -> String {
        let raw = path.to_string_lossy();
        raw.strip_prefix(r"\\?\")
            .unwrap_or(&raw)
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    async fn open_project(
        gateway: &Arc<ProjectGateway>,
        reads: &ReadLimiter,
        alias: &str,
    ) -> Result<(Arc<ProjectContext>, Arc<ProjectExecution>)> {
        let context = gateway
            .project_context(alias, reads, None, &CancellationToken::new())
            .await
            .map_err(|e| anyhow!("project_context({alias}) failed: {e}"))?;
        let execution = gateway
            .project_execution(&context)
            .await
            .map_err(|e| anyhow!("project_execution({alias}) failed: {e}"))?;
        Ok((context, execution))
    }

    async fn update_registry_with_idle_release<F, T>(
        gateway: &Arc<ProjectGateway>,
        data_root: PathBuf,
        op: F,
    ) -> Result<T>
    where
        F: FnOnce(&mut ProjectRegistry) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let gw = gateway.clone();
        let stop_poller = stop.clone();
        let poller = tokio::spawn(async move {
            while !stop_poller.load(Ordering::Acquire) {
                gw.release_requested_idle_project();
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        let result = tokio::task::spawn_blocking(move || {
            let mut registry = ProjectRegistry::open(&data_root)?;
            op(&mut registry)
        })
        .await?;
        stop.store(true, Ordering::Release);
        let _ = poller.await;
        result
    }

    fn send_helper_frame(helper_path: &Path, payload: &Value) -> Result<Value> {
        let bytes = serde_json::to_vec(payload)?;
        let mut child = Command::new(helper_path)
            .arg("--serve-mxc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Failed to spawn helper binary for direct wire test")?;
        {
            let mut stdin = child.stdin.take().context("Helper stdin unavailable")?;
            stdin.write_all(&(bytes.len() as u32).to_le_bytes())?;
            stdin.write_all(&bytes)?;
            stdin.flush()?;
        }
        let mut stdout = child.stdout.take().context("Helper stdout unavailable")?;
        let mut stderr = child.stderr.take().context("Helper stderr unavailable")?;
        let mut len_buf = [0u8; 4];
        let mut response_bytes = Vec::new();
        let read_res = stdout.read_exact(&mut len_buf).and_then(|()| {
            let len = u32::from_le_bytes(len_buf) as usize;
            response_bytes.resize(len, 0);
            stdout.read_exact(&mut response_bytes)
        });
        let mut stderr_text = String::new();
        let _ = stderr.read_to_string(&mut stderr_text);
        let status = child.wait()?;
        match read_res {
            Ok(()) => {
                let parsed: Value = serde_json::from_slice(&response_bytes)?;
                Ok(parsed)
            }
            Err(_) => Ok(json!({
                "ok": false,
                "processExitCode": status.code(),
                "error": stderr_text.trim()
            })),
        }
    }

    fn assert_all_role_ok(label: &str, outcome: &RoleProbeOutcome) -> Result<()> {
        if !(outcome.tcp_out_ok && outcome.udp_out_ok && outcome.tcp_in_ok && outcome.udp_in_ok) {
            bail!(
                "{label} expected all 4 directions ok, got tcpOut={} udpOut={} tcpIn={} udpIn={}",
                outcome.tcp_out_ok,
                outcome.udp_out_ok,
                outcome.tcp_in_ok,
                outcome.udp_in_ok
            );
        }
        Ok(())
    }

    fn assert_all_role_blocked(label: &str, outcome: &RoleProbeOutcome) -> Result<()> {
        if outcome.tcp_out_ok || outcome.udp_out_ok || outcome.tcp_in_ok || outcome.udp_in_ok {
            bail!(
                "{label} expected all 4 directions blocked, got tcpOut={} udpOut={} tcpIn={} udpIn={}",
                outcome.tcp_out_ok,
                outcome.udp_out_ok,
                outcome.tcp_in_ok,
                outcome.udp_in_ok
            );
        }
        Ok(())
    }

    pub async fn run() -> Result<()> {
        let args = Args::parse()?;
        let harness = HostNetHarness::start(args.bind_ip).await?;
        let reads = ReadLimiter::default();
        let mut checks = BTreeMap::<String, Value>::new();
        let mut lookups = BTreeMap::new();

        let (alpha_id, beta_id) = {
            let reg = ProjectRegistry::open(&args.data_root)?;
            (reg.find("alpha")?.project_id, reg.find("beta")?.project_id)
        };

        let gateway = Arc::new(ProjectGateway::open_for_client_with_helper(
            &args.data_root,
            WorkspaceMode::SandboxedExec,
            "local",
            args.helper_path.clone(),
        )?);

        // =====================================================================
        // 1. Verify runner metadata, offline baseline (000), and controlled Git
        // =====================================================================
        let (_alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;
        if alpha_exec.runner.describe().network != "none" {
            bail!("Runner default network metadata must stay 'none'.");
        }
        if !alpha_exec.runner.host_loopback_available() {
            bail!("Expected verified MXC runner to advertise host_loopback_available=true.");
        }
        let git_status_0 = alpha_exec
            .runner
            .git_status(_alpha_ctx.workspace.clone(), CancellationToken::new())
            .await
            .map_err(|e| anyhow!("Controlled git_status failed: {}", e.message()))?;
        if !git_status_0.clean {
            bail!("Expected clean initial git fixture on alpha.");
        }

        // Baseline 000 ReadOnly
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = build_full_boundary_command(
                &args,
                &harness,
                &p_tok,
                None,
                "ro-000-must-fail.txt",
                1200,
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::ReadOnly,
                None,
                25,
            )
            .await?;
            let in_results = drivers.finish().await;
            if res.result.exit_code != Some(0) {
                bail!(
                    "000 read-only exited {:?}: {}",
                    res.result.exit_code,
                    res.result.stderr
                );
            }
            let out: BoundaryOutcome = serde_json::from_str(res.result.stdout.trim())
                .with_context(|| format!("Invalid JSON from 000 RO: {}", res.result.stdout))?;
            assert_all_role_blocked("000-ro-parent", &out.parent)?;
            if in_results.iter().any(|&ok| ok)
                || harness.tcp_count(&p_tok.tcp_out).await != 0
                || harness.udp_count(&p_tok.udp_out).await != 0
            {
                bail!("000 read-only unexpectedly delivered packets to/from host.");
            }
            if !out.read_project_ok || out.write_project_ok || !out.write_git_blocked {
                bail!("000 read-only boundary mismatch: {out:?}");
            }
            if !out.scratch_writable || Path::new(&out.scratch_dir).exists() {
                bail!("000 read-only scratch was not writable or not cleaned up.");
            }
            if !out.setup_ran.is_empty() {
                bail!("ReadOnly shell must not run write-only setup script.");
            }
            lookups.insert("000-read-only", out.dns_lookup);
        }

        // Baseline 000 WorkspaceWrite (also verifies Go binding + append setup offline)
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = build_full_boundary_command(
                &args,
                &harness,
                &p_tok,
                None,
                "pc4-offline-write.txt",
                1200,
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::WorkspaceWrite,
                None,
                25,
            )
            .await?;
            let in_results = drivers.finish().await;
            if res.result.exit_code != Some(0) {
                bail!(
                    "000 write exited {:?}: {}",
                    res.result.exit_code,
                    res.result.stderr
                );
            }
            let out: BoundaryOutcome = serde_json::from_str(res.result.stdout.trim())?;
            assert_all_role_blocked("000-write-parent", &out.parent)?;
            if in_results.iter().any(|&ok| ok)
                || harness.tcp_count(&p_tok.tcp_out).await != 0
                || harness.udp_count(&p_tok.udp_out).await != 0
            {
                bail!("000 workspace-write unexpectedly delivered packets.");
            }
            if !out.write_project_ok
                || out.setup_ran != "append-ok"
                || out.goproxy != "off"
                || !out.gopath_in_tool_home
                || comparable_path(Path::new(&out.goroot)) != comparable_path(&args.goroot)
            {
                bail!("000 workspace-write setup/binding check failed: {out:?}");
            }
            if !res
                .changes
                .iter()
                .any(|p| p.path == "pc4-offline-write.txt")
            {
                bail!("000 workspace-write did not report expected workspace change.");
            }
            let _ = fs::remove_file(args.alpha_root.join("pc4-offline-write.txt"));
            lookups.insert("000-workspace-write", out.dns_lookup);
        }
        checks.insert(
            "1_verify_and_offline_baseline".into(),
            json!({"passed": true, "runnerNetwork": "none", "hostLoopbackAvailable": true, "gitStatusOffline": true}),
        );

        // Drop alpha handles before updating registry via idle release.
        drop(alpha_exec);
        drop(_alpha_ctx);

        // =====================================================================
        // 2. Grant (alpha, local, ReadOnly) = 001 (v1): wait + background,
        //    parent + child bidirectional TCP/UDP + boundaries
        // =====================================================================
        let ro_grant_change =
            update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                reg.set_shell_network(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0,
                )
            })
            .await?;
        if ro_grant_change.grant_version != Some(1) || ro_grant_change.policy_version != 1 {
            bail!("Unexpected ReadOnly grant version: {ro_grant_change:?}");
        }

        let (alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;
        let ro_v1 = grant(
            alpha_id,
            "local",
            ShellNetworkRole::ReadOnly,
            NetworkSwitches::HOST_ONLY,
            1,
        );

        // 2a. Wait path with parent + child bidirectional TCP & UDP + all boundaries
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let c_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound, &c_tok.inbound]);
            let cmd = build_full_boundary_command(
                &args,
                &harness,
                &p_tok,
                Some(&c_tok),
                "ro-001-must-fail.txt",
                2500,
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::ReadOnly,
                Some(ro_v1.clone()),
                30,
            )
            .await?;
            let in_results = drivers.finish().await;
            if res.result.exit_code != Some(0) {
                bail!(
                    "001 RO wait exited {:?}: {}",
                    res.result.exit_code,
                    res.result.stderr
                );
            }
            let out: BoundaryOutcome = serde_json::from_str(res.result.stdout.trim())
                .with_context(|| format!("Invalid JSON from 001 RO: {}", res.result.stdout))?;
            let child = out
                .child
                .as_ref()
                .ok_or_else(|| anyhow!("Missing child process probe result"))?;
            if child.pid == out.parent.pid {
                bail!("Child probe did not run in a separate process.");
            }
            assert_all_role_ok("001-ro-parent", &out.parent)?;
            assert_all_role_ok("001-ro-child", child)?;
            if !in_results.iter().all(|&ok| ok)
                || harness.tcp_count(&p_tok.tcp_out).await != 1
                || harness.udp_count(&p_tok.udp_out).await != 1
                || harness.tcp_count(&c_tok.tcp_out).await != 1
                || harness.udp_count(&c_tok.udp_out).await != 1
            {
                bail!("001 RO host side did not observe all 8 bidirectional exchanges.");
            }
            if !out.read_project_ok
                || out.write_project_ok
                || args.alpha_root.join("ro-001-must-fail.txt").exists()
                || !out.write_git_blocked
                || args
                    .alpha_root
                    .join(".git")
                    .join("pc4-git-must-fail.txt")
                    .exists()
                || !out.read_tool_ok
                || !out.write_tool_blocked
                || args
                    .tools_root
                    .join("pc4-tool-write-must-fail.txt")
                    .exists()
                || !out.read_beta_blocked
                || !out.scratch_writable
                || Path::new(&out.scratch_dir).exists()
                || !out.setup_ran.is_empty()
            {
                bail!("001 RO boundary enforcement failed: {out:?}");
            }
            lookups.insert("001-read-only", out.dns_lookup);
        }

        // 2b. Background task path with 001
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &p_tok,
                    2500
                )
            );
            let started = alpha_exec
                .tasks
                .start_shell_with_network(
                    cmd,
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    25,
                )
                .await
                .map_err(|e| anyhow!("start_shell_with_network failed: {e}"))?;
            let task_id: Uuid = started.structured["taskId"]
                .as_str()
                .context("Missing taskId")?
                .parse()?;
            let done = poll_task_done(&alpha_exec.tasks, task_id, Duration::from_secs(25)).await?;
            let in_results = drivers.finish().await;
            if done["status"].as_str() != Some("succeeded") {
                bail!("001 RO background task did not succeed: {done}");
            }
            let stdout = done["output"]["stdout"].as_str().unwrap_or("").trim();
            let role_out: RoleProbeOutcome = serde_json::from_str(stdout)?;
            assert_all_role_ok("001-ro-bg", &role_out)?;
            if !in_results.iter().all(|&ok| ok)
                || harness.tcp_count(&p_tok.tcp_out).await != 1
                || harness.udp_count(&p_tok.udp_out).await != 1
            {
                bail!("001 RO background host side did not observe all 4 exchanges.");
            }
        }
        checks.insert(
            "2_001_read_only_wait_background_parent_child_boundaries".into(),
            json!({"passed": true, "parentChildDirectionsVerified": 8, "backgroundVerified": true, "scratchCleaned": true}),
        );

        // =====================================================================
        // 3. Role isolation, stale version & unverified switch rejection
        //    (strictly zero side effects)
        // =====================================================================
        let sentinel_role = args.alpha_root.join("pc4-must-not-exist-role.txt");
        let write_sentinel_cmd =
            "[IO.File]::WriteAllText((Join-Path $PWD 'pc4-must-not-exist-role.txt'), 'bad')";
        for (label, access, bad_grant) in [
            (
                "ungranted-write-role",
                NativeShellAccess::WorkspaceWrite,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::WorkspaceWrite,
                    NetworkSwitches::HOST_ONLY,
                    1,
                ),
            ),
            (
                "mismatched-grant-role",
                NativeShellAccess::WorkspaceWrite,
                ro_v1.clone(),
            ),
            (
                "wrong-grant-version-99",
                NativeShellAccess::ReadOnly,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    99,
                ),
            ),
            (
                "zero-grant-version",
                NativeShellAccess::ReadOnly,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0,
                ),
            ),
            (
                "unverified-internet-only",
                NativeShellAccess::ReadOnly,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches {
                        egress_default: true,
                        ingress_default: false,
                        host_loopback: false,
                    },
                    1,
                ),
            ),
            (
                "unverified-private-inbound",
                NativeShellAccess::ReadOnly,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches {
                        egress_default: false,
                        ingress_default: true,
                        host_loopback: false,
                    },
                    1,
                ),
            ),
            (
                "unverified-all-111",
                NativeShellAccess::ReadOnly,
                grant(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches {
                        egress_default: true,
                        ingress_default: true,
                        host_loopback: true,
                    },
                    1,
                ),
            ),
        ] {
            let err = alpha_exec
                .tasks
                .execute_shell_with_network(
                    write_sentinel_cmd.into(),
                    ".".into(),
                    access,
                    Some(bad_grant),
                    10,
                    CancellationToken::new(),
                )
                .await;
            if err.is_ok() {
                bail!("Case {label} must be rejected.");
            }
            if sentinel_role.exists() {
                bail!("Rejected case {label} produced a filesystem side effect!");
            }
        }
        checks.insert(
            "3_role_version_unverified_rejection_zero_side_effects".into(),
            json!({"passed": true, "rejectedCases": 7}),
        );

        drop(alpha_exec);
        drop(alpha_ctx);

        // =====================================================================
        // 4. Grant (alpha, local, WorkspaceWrite) = 001 (v2): env init +
        //    bindings + append setup + parent/child bidirectional + boundaries
        // =====================================================================
        let ww_change =
            update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                reg.set_shell_network(
                    alpha_id,
                    "local",
                    ShellNetworkRole::WorkspaceWrite,
                    NetworkSwitches::HOST_ONLY,
                    1,
                )
            })
            .await?;
        if ww_change.grant_version != Some(2) || ww_change.policy_version != 2 {
            bail!("Unexpected WorkspaceWrite grant version: {ww_change:?}");
        }
        let ww_v2 = grant(
            alpha_id,
            "local",
            ShellNetworkRole::WorkspaceWrite,
            NetworkSwitches::HOST_ONLY,
            2,
        );

        let (alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let c_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound, &c_tok.inbound]);
            let cmd = build_full_boundary_command(
                &args,
                &harness,
                &p_tok,
                Some(&c_tok),
                "pc4-write-001.txt",
                2500,
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::WorkspaceWrite,
                Some(ww_v2.clone()),
                30,
            )
            .await?;
            let in_results = drivers.finish().await;
            if res.result.exit_code != Some(0) {
                bail!(
                    "001 WW exited {:?}: {}",
                    res.result.exit_code,
                    res.result.stderr
                );
            }
            let out: BoundaryOutcome = serde_json::from_str(res.result.stdout.trim())
                .with_context(|| format!("Invalid JSON from 001 WW: {}", res.result.stdout))?;
            let child = out
                .child
                .as_ref()
                .ok_or_else(|| anyhow!("Missing child process probe result in WW"))?;
            if child.pid == out.parent.pid {
                bail!("WW child probe did not run in a separate process.");
            }
            assert_all_role_ok("001-ww-parent", &out.parent)?;
            assert_all_role_ok("001-ww-child", child)?;
            if !in_results.iter().all(|&ok| ok)
                || harness.tcp_count(&p_tok.tcp_out).await != 1
                || harness.udp_count(&p_tok.udp_out).await != 1
                || harness.tcp_count(&c_tok.tcp_out).await != 1
                || harness.udp_count(&c_tok.udp_out).await != 1
            {
                bail!("001 WW host side did not observe all 8 bidirectional exchanges.");
            }
            if !out.read_project_ok
                || !out.write_project_ok
                || !res.changes.iter().any(|p| p.path == "pc4-write-001.txt")
                || !out.write_git_blocked
                || args
                    .alpha_root
                    .join(".git")
                    .join("pc4-git-must-fail.txt")
                    .exists()
                || !out.read_tool_ok
                || !out.write_tool_blocked
                || args
                    .tools_root
                    .join("pc4-tool-write-must-fail.txt")
                    .exists()
                || !out.read_beta_blocked
                || !out.scratch_writable
                || Path::new(&out.scratch_dir).exists()
                || out.setup_ran != "append-ok"
                || out.goproxy != "off"
                || !out.gopath_in_tool_home
                || comparable_path(Path::new(&out.goroot)) != comparable_path(&args.goroot)
            {
                bail!("001 WW environment/boundary verification failed: {out:?}");
            }
            // Controlled Git stays offline and sees the workspace file created by 001 WW.
            let git_after = alpha_exec
                .runner
                .git_status(alpha_ctx.workspace.clone(), CancellationToken::new())
                .await
                .map_err(|e| anyhow!("git_status after 001 WW failed: {}", e.message()))?;
            if !git_after
                .entries
                .iter()
                .any(|entry| entry.path == "pc4-write-001.txt")
            {
                bail!("Controlled git_status did not observe pc4-write-001.txt.");
            }
            let _ = fs::remove_file(args.alpha_root.join("pc4-write-001.txt"));
            lookups.insert("001-workspace-write", out.dns_lookup);
        }
        checks.insert(
            "4_001_workspace_write_env_bindings_append_boundaries".into(),
            json!({"passed": true, "parentChildDirectionsVerified": 8, "goBindingVerified": true, "appendSetupVerified": true, "gitBoundaryPreserved": true}),
        );

        // =====================================================================
        // 5. Concurrency ([001, 000]), multi-project & multi-client isolation
        // =====================================================================
        // 5a. Same-project concurrency: alpha 001 + alpha 000 simultaneously
        {
            let tok_001 = RoleProbeTokens::prepare(&harness).await?;
            let tok_000 = RoleProbeTokens::prepare(&harness).await?;
            let drivers =
                InboundDrivers::start(args.bind_ip, &[&tok_001.inbound, &tok_000.inbound]);
            let cmd_001 = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &tok_001,
                    2500
                )
            );
            let cmd_000 = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &tok_000,
                    1200
                )
            );
            let (res_001, res_000) = tokio::join!(
                run_wait_shell(
                    &alpha_exec.tasks,
                    cmd_001,
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    30,
                ),
                run_wait_shell(
                    &alpha_exec.tasks,
                    cmd_000,
                    NativeShellAccess::ReadOnly,
                    None,
                    30
                ),
            );
            let in_results = drivers.finish().await;
            let res_001 = res_001?;
            let res_000 = res_000?;
            let out_001: RoleProbeOutcome = serde_json::from_str(res_001.result.stdout.trim())?;
            let out_000: RoleProbeOutcome = serde_json::from_str(res_000.result.stdout.trim())?;
            assert_all_role_ok("concurrent-same-project-001", &out_001)?;
            assert_all_role_blocked("concurrent-same-project-000", &out_000)?;
            if !(in_results[0] && in_results[1] && !in_results[2] && !in_results[3])
                || harness.tcp_count(&tok_001.tcp_out).await != 1
                || harness.udp_count(&tok_001.udp_out).await != 1
                || harness.tcp_count(&tok_000.tcp_out).await != 0
                || harness.udp_count(&tok_000.udp_out).await != 0
            {
                bail!("Same-project [001, 000] concurrency had unexpected traffic: {in_results:?}");
            }
        }

        // 5b. Cross-project concurrency & isolation: alpha (001) + beta (000)
        {
            let (_beta_ctx, beta_exec) = open_project(&gateway, &reads, "beta").await?;
            // Alpha's grant must be rejected on beta.
            if beta_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Cross-project grant (alpha grant on beta) must be rejected.");
            }
            // Beta has no grant of its own.
            if beta_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(grant(
                        beta_id,
                        "local",
                        ShellNetworkRole::ReadOnly,
                        NetworkSwitches::HOST_ONLY,
                        1,
                    )),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Ungranted beta 001 must be rejected.");
            }

            let tok_alpha = RoleProbeTokens::prepare(&harness).await?;
            let tok_beta = RoleProbeTokens::prepare(&harness).await?;
            let drivers =
                InboundDrivers::start(args.bind_ip, &[&tok_alpha.inbound, &tok_beta.inbound]);
            let cmd_alpha = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &tok_alpha,
                    2500
                )
            );
            let cmd_beta = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &tok_beta,
                    1200
                )
            );
            let (res_alpha, res_beta) = tokio::join!(
                run_wait_shell(
                    &alpha_exec.tasks,
                    cmd_alpha,
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    30,
                ),
                run_wait_shell(
                    &beta_exec.tasks,
                    cmd_beta,
                    NativeShellAccess::ReadOnly,
                    None,
                    30
                ),
            );
            let in_results = drivers.finish().await;
            let out_alpha: RoleProbeOutcome =
                serde_json::from_str(res_alpha?.result.stdout.trim())?;
            let out_beta: RoleProbeOutcome = serde_json::from_str(res_beta?.result.stdout.trim())?;
            assert_all_role_ok("concurrent-cross-project-alpha-001", &out_alpha)?;
            assert_all_role_blocked("concurrent-cross-project-beta-000", &out_beta)?;
            if !(in_results[0] && in_results[1] && !in_results[2] && !in_results[3])
                || harness.tcp_count(&tok_alpha.tcp_out).await != 1
                || harness.udp_count(&tok_alpha.udp_out).await != 1
                || harness.tcp_count(&tok_beta.tcp_out).await != 0
                || harness.udp_count(&tok_beta.udp_out).await != 0
            {
                bail!("Cross-project concurrency had unexpected traffic: {in_results:?}");
            }
        }

        // 5c. Multi-client isolation: open alpha in client "gateway" (which has SandboxedExec
        //     but NO network grant; only "local" has 001).
        drop(alpha_exec);
        drop(alpha_ctx);
        {
            let stop_poller = Arc::new(AtomicBool::new(false));
            let gw_local = gateway.clone();
            let stop_flag = stop_poller.clone();
            let poller = tokio::spawn(async move {
                while !stop_flag.load(Ordering::Acquire) {
                    gw_local.release_requested_idle_project();
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            });
            let remote_gateway = Arc::new(ProjectGateway::open_for_client_with_helper(
                &args.data_root,
                WorkspaceMode::SandboxedExec,
                "gateway",
                args.helper_path.clone(),
            )?);
            let (_gw_ctx, gw_exec) = open_project(&remote_gateway, &reads, "alpha").await?;
            stop_poller.store(true, Ordering::Release);
            let _ = poller.await;

            // Cannot replay "local" grant in "gateway" client session.
            if gw_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Client 'gateway' must reject 'local' client's grant.");
            }
            // Cannot claim a "gateway" grant when none exists.
            if gw_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(grant(
                        alpha_id,
                        "gateway",
                        ShellNetworkRole::ReadOnly,
                        NetworkSwitches::HOST_ONLY,
                        1,
                    )),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Client 'gateway' must reject ungranted 001.");
            }
            // Offline 000 still works under "gateway".
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &p_tok,
                    1200
                )
            );
            let res =
                run_wait_shell(&gw_exec.tasks, cmd, NativeShellAccess::ReadOnly, None, 25).await?;
            let in_results = drivers.finish().await;
            let out: RoleProbeOutcome = serde_json::from_str(res.result.stdout.trim())?;
            assert_all_role_blocked("gateway-client-000", &out)?;
            if in_results.iter().any(|&ok| ok) {
                bail!("Client 'gateway' offline 000 unexpectedly received inbound traffic.");
            }
            drop(gw_exec);
            drop(_gw_ctx);
            remote_gateway.close().await.map_err(|e| anyhow!("{e}"))?;
            drop(remote_gateway);
        }
        checks.insert(
            "5_concurrency_multi_project_multi_client".into(),
            json!({"passed": true, "sameProject001And000": true, "crossProjectAlphaBeta": true, "multiClientLocalVsGateway": true}),
        );

        // =====================================================================
        // 6. Timeout, cancellation, process-tree & scratch cleanup under 001
        // =====================================================================
        let (_alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;

        // 6a. Timeout under 001 with child process + scratch file
        {
            let coord = TcpListener::bind(SocketAddr::new(IpAddr::V4(args.bind_ip), 0)).await?;
            let coord_port = coord.local_addr()?.port();
            let coord_task = tokio::spawn(async move {
                let (stream, _) =
                    tokio::time::timeout(Duration::from_secs(15), coord.accept()).await??;
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
                    .await??;
                Ok::<String, anyhow::Error>(line.trim().to_owned())
            });
            let cmd = format!(
                r#"
$ErrorActionPreference = 'Stop'
$sf = Join-Path $env:TEMP 'pc4-timeout-scratch.txt'
[IO.File]::WriteAllText($sf, 'alive')
$psExe = (Get-Process -Id $PID).Path
$child = Start-Process -FilePath $psExe -ArgumentList @('-NoLogo','-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30') -PassThru -WindowStyle Hidden
$c = [Net.Sockets.TcpClient]::new()
$c.Connect([Net.IPAddress]::Parse({ip}), {port})
$w = [IO.StreamWriter]::new($c.GetStream())
$w.AutoFlush = $true
$w.WriteLine("$($child.Id)|$($env:TEMP)")
$c.Close()
Start-Sleep -Seconds 30
"#,
                ip = ps_quote(&args.bind_ip.to_string()),
                port = coord_port
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::ReadOnly,
                Some(ro_v1.clone()),
                3,
            )
            .await?;
            let report = coord_task.await??;
            let (pid_str, scratch_dir) = report
                .split_once('|')
                .ok_or_else(|| anyhow!("Malformed timeout coord report: {report}"))?;
            let child_pid: u32 = pid_str.parse()?;
            if !res.result.timed_out {
                bail!("Expected 001 timeout test to report timed_out=true.");
            }
            if !wait_process_gone(child_pid, Duration::from_secs(5))? {
                bail!("Child PID {child_pid} survived 001 command timeout!");
            }
            if Path::new(scratch_dir).exists() {
                bail!("Scratch directory survived 001 command timeout!");
            }
        }

        // 6b. Cancellation under 001 background task with child process + scratch file
        {
            let coord = TcpListener::bind(SocketAddr::new(IpAddr::V4(args.bind_ip), 0)).await?;
            let coord_port = coord.local_addr()?.port();
            let cmd = format!(
                r#"
$ErrorActionPreference = 'Stop'
$sf = Join-Path $env:TEMP 'pc4-cancel-scratch.txt'
[IO.File]::WriteAllText($sf, 'alive')
$psExe = (Get-Process -Id $PID).Path
$child = Start-Process -FilePath $psExe -ArgumentList @('-NoLogo','-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30') -PassThru -WindowStyle Hidden
$c = [Net.Sockets.TcpClient]::new()
$c.Connect([Net.IPAddress]::Parse({ip}), {port})
$w = [IO.StreamWriter]::new($c.GetStream())
$w.AutoFlush = $true
$w.WriteLine("$($child.Id)|$($env:TEMP)")
$c.Close()
Start-Sleep -Seconds 30
"#,
                ip = ps_quote(&args.bind_ip.to_string()),
                port = coord_port
            );
            let started = alpha_exec
                .tasks
                .start_shell_with_network(
                    cmd,
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    30,
                )
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let task_id: Uuid = started.structured["taskId"]
                .as_str()
                .context("Missing cancel taskId")?
                .parse()?;
            let (stream, _) =
                tokio::time::timeout(Duration::from_secs(15), coord.accept()).await??;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line)).await??;
            let (pid_str, scratch_dir) = line
                .trim()
                .split_once('|')
                .ok_or_else(|| anyhow!("Malformed cancel coord report"))?;
            let child_pid: u32 = pid_str.parse()?;

            let cancelled = alpha_exec
                .tasks
                .cancel(task_id)
                .await
                .map_err(|e| anyhow!("Task cancel failed: {e}"))?;
            if cancelled.structured["status"].as_str() != Some("cancelled") {
                bail!("Expected cancelled status, got {}", cancelled.structured);
            }
            if !wait_process_gone(child_pid, Duration::from_secs(5))? {
                bail!("Child PID {child_pid} survived 001 cancellation!");
            }
            if Path::new(scratch_dir).exists() {
                bail!("Scratch directory survived 001 cancellation!");
            }
        }

        // 6c. Offline 000 still works and blocks immediately after timeout & cancellation
        {
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &p_tok,
                    1200
                )
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::ReadOnly,
                None,
                25,
            )
            .await?;
            let in_results = drivers.finish().await;
            let out: RoleProbeOutcome = serde_json::from_str(res.result.stdout.trim())?;
            assert_all_role_blocked("post-timeout-cancel-000", &out)?;
            if in_results.iter().any(|&ok| ok) {
                bail!("Post-timeout/cancel 000 unexpectedly received inbound traffic.");
            }
        }
        checks.insert(
            "6_timeout_cancel_process_tree_scratch_cleanup".into(),
            json!({"passed": true, "timeoutCleanup": true, "cancelCleanup": true, "postCleanup000Offline": true}),
        );

        // =====================================================================
        // 7. Active task blocks revocation -> idle release allows revocation ->
        //    stale version rejected (zero side effects) -> monotonic recovery
        // =====================================================================
        {
            let gate = TcpListener::bind(SocketAddr::new(IpAddr::V4(args.bind_ip), 0)).await?;
            let gate_port = gate.local_addr()?.port();
            let hold_cmd = format!(
                r#"
$ErrorActionPreference = 'Stop'
$c = [Net.Sockets.TcpClient]::new()
$c.Connect([Net.IPAddress]::Parse({ip}), {port})
$s = $c.GetStream()
$w = [IO.StreamWriter]::new($s)
$w.AutoFlush = $true
$w.WriteLine('active')
$buf = [byte[]]::new(16)
[void]$s.Read($buf, 0, 16)
$c.Close()
Write-Output 'released'
"#,
                ip = ps_quote(&args.bind_ip.to_string()),
                port = gate_port
            );
            let started = alpha_exec
                .tasks
                .start_shell_with_network(
                    hold_cmd,
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    30,
                )
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let task_id: Uuid = started.structured["taskId"]
                .as_str()
                .context("Missing active taskId")?
                .parse()?;
            let (mut hold_stream, _) =
                tokio::time::timeout(Duration::from_secs(15), gate.accept()).await??;
            let mut ready_buf = [0u8; 7];
            tokio::time::timeout(
                Duration::from_secs(10),
                hold_stream.read_exact(&mut ready_buf),
            )
            .await??;

            // Attempt revocation while task is active (even with gateway idle poller active!): MUST FAIL.
            let blocked_revoke =
                update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                    reg.revoke_shell_network(alpha_id, "local", ShellNetworkRole::ReadOnly, 2)
                })
                .await;
            if blocked_revoke.is_ok() {
                bail!("Active 001 task must block network grant revocation!");
            }

            // Release the held task and wait for clean completion.
            let _ = hold_stream.shutdown().await;
            drop(hold_stream);
            let done = poll_task_done(&alpha_exec.tasks, task_id, Duration::from_secs(15)).await?;
            if done["status"].as_str() != Some("succeeded") {
                bail!("Held 001 task did not finish cleanly: {done}");
            }
        }

        // Now drop local alpha handles -> idle release lets revocation succeed!
        drop(alpha_exec);
        drop(_alpha_ctx);

        let revoke_ro =
            update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                reg.revoke_shell_network(alpha_id, "local", ShellNetworkRole::ReadOnly, 2)
            })
            .await?;
        if revoke_ro.grant_version.is_some() || revoke_ro.policy_version != 3 {
            bail!("Unexpected ReadOnly revoke result: {revoke_ro:?}");
        }

        // Verify ReadOnly v1 is rejected, ReadOnly 000 still works, and WorkspaceWrite v2 still works.
        {
            let (_alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;
            if alpha_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Revoked ReadOnly v1 grant must be rejected.");
            }
            // WorkspaceWrite v2 unaffected by ReadOnly revocation!
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &p_tok,
                    2500
                )
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::WorkspaceWrite,
                Some(ww_v2.clone()),
                25,
            )
            .await?;
            let in_results = drivers.finish().await;
            let out: RoleProbeOutcome = serde_json::from_str(res.result.stdout.trim())?;
            assert_all_role_ok("ww-v2-unaffected-by-ro-revoke", &out)?;
            if !in_results.iter().all(|&ok| ok) {
                bail!("WorkspaceWrite v2 failed after ReadOnly revoke.");
            }
        }

        // Revoke WorkspaceWrite (v2 -> policy_version 4), verify stale v2 rejected with zero side effects,
        // then re-grant ReadOnly (v5) and verify ABA protection (stale v1 still fails, fresh v5 succeeds).
        let revoke_ww =
            update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                reg.revoke_shell_network(alpha_id, "local", ShellNetworkRole::WorkspaceWrite, 3)
            })
            .await?;
        if revoke_ww.policy_version != 4 {
            bail!("Unexpected WorkspaceWrite revoke result: {revoke_ww:?}");
        }
        let regrant_ro =
            update_registry_with_idle_release(&gateway, args.data_root.clone(), move |reg| {
                reg.set_shell_network(
                    alpha_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    4,
                )
            })
            .await?;
        if regrant_ro.grant_version != Some(5) || regrant_ro.policy_version != 5 {
            bail!("Unexpected ReadOnly re-grant result: {regrant_ro:?}");
        }

        {
            let (_alpha_ctx, alpha_exec) = open_project(&gateway, &reads, "alpha").await?;
            let revoked_sentinel = args.alpha_root.join("pc4-revoked-ww-sentinel.txt");
            if alpha_exec
                .tasks
                .execute_shell_with_network(
                    "[IO.File]::WriteAllText((Join-Path $PWD 'pc4-revoked-ww-sentinel.txt'), 'bad')".into(),
                    ".".into(),
                    NativeShellAccess::WorkspaceWrite,
                    Some(ww_v2.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Revoked WorkspaceWrite v2 must be rejected.");
            }
            if revoked_sentinel.exists() {
                bail!("Revoked WorkspaceWrite v2 produced a filesystem side effect!");
            }
            // Stale ReadOnly v1 must STILL fail even after ReadOnly was re-granted at v5 (ABA protection).
            if alpha_exec
                .tasks
                .execute_shell_with_network(
                    "Write-Output nope".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(ro_v1.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_ok()
            {
                bail!("Stale ReadOnly v1 must stay rejected after monotonic re-grant to v5.");
            }
            // Fresh ReadOnly v5 succeeds and exchanges all 4 bidirectional markers!
            let ro_v5 = grant(
                alpha_id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                5,
            );
            let p_tok = RoleProbeTokens::prepare(&harness).await?;
            let drivers = InboundDrivers::start(args.bind_ip, &[&p_tok.inbound]);
            let cmd = format!(
                "{} | ConvertTo-Json -Compress",
                build_role_probe_ps_body(
                    args.bind_ip,
                    harness.tcp_port,
                    harness.udp_port,
                    &p_tok,
                    2500
                )
            );
            let res = run_wait_shell(
                &alpha_exec.tasks,
                cmd,
                NativeShellAccess::ReadOnly,
                Some(ro_v5),
                25,
            )
            .await?;
            let in_results = drivers.finish().await;
            let out: RoleProbeOutcome = serde_json::from_str(res.result.stdout.trim())?;
            assert_all_role_ok("regranted-ro-v5", &out)?;
            if !in_results.iter().all(|&ok| ok) {
                bail!("Re-granted ReadOnly v5 failed host inbound check.");
            }
        }
        checks.insert(
            "7_active_revoke_block_revocation_aba_recovery".into(),
            json!({"passed": true, "activeTaskBlockedRevoke": true, "roleIsolatedRevoke": true, "abaStaleVersionRejected": true, "regrantV5Verified": true}),
        );

        gateway.close().await.map_err(|e| anyhow!("{e}"))?;

        // =====================================================================
        // 8. Direct helper wire-protocol rejection & runner base-config check
        // =====================================================================
        {
            let alpha_handle = open_directory_no_follow(&args.alpha_root)?;
            let alpha_ident = file_identity(&alpha_handle)?;
            let private_storage = args.data_root.join(alpha_id.to_string());
            let wire_scratch = args
                .data_root
                .join(format!("wire-scratch-{}", Uuid::new_v4()));
            fs::create_dir_all(&wire_scratch)?;

            let base_launch = |request: Value| {
                json!({
                    "projectRoot": {
                        "path": args.alpha_root,
                        "identity": {
                            "device": alpha_ident.device,
                            "file": alpha_ident.file
                        }
                    },
                    "projectStorage": private_storage,
                    "scratchRoot": wire_scratch,
                    "toolRoots": [],
                    "excludedToolRoots": [],
                    "request": request
                })
            };

            // 8a. Valid verify frame returns network=none and shell_network_v1=["host-only"]
            let valid_verify = send_helper_frame(
                &args.helper_path,
                &base_launch(json!({"operation": "verify"})),
            )?;
            if valid_verify["ok"].as_bool() != Some(true)
                || valid_verify["value"]["network"].as_str() != Some("none")
                || valid_verify["value"]["shell_network_v1"] != json!(["host-only"])
            {
                bail!("Direct helper verify returned unexpected response: {valid_verify}");
            }

            // 8b. Reject malformed / unauthorized wire frames against the real helper binary
            let mut rejected_frames = 0usize;
            let invalid_payloads = vec![
                (
                    "verify-with-shellNetworkV1",
                    base_launch(json!({
                        "operation": "verify",
                        "shellNetworkV1": {"mode": "host-only", "role": "read-only", "grantVersion": 1}
                    })),
                ),
                (
                    "git-status-with-shellNetworkV1",
                    base_launch(json!({
                        "operation": "git-status",
                        "shellNetworkV1": {"mode": "host-only", "role": "read-only", "grantVersion": 1}
                    })),
                ),
                (
                    "shell-unknown-network-field",
                    base_launch(json!({
                        "operation": "shell",
                        "access": "read-only",
                        "command": "Write-Output nope",
                        "cwd": ".",
                        "timeoutSeconds": 10,
                        "network": "host-only"
                    })),
                ),
                (
                    "shell-unknown-shellNetworkV2-field",
                    base_launch(json!({
                        "operation": "shell",
                        "access": "read-only",
                        "command": "Write-Output nope",
                        "cwd": ".",
                        "timeoutSeconds": 10,
                        "shellNetworkV2": {"mode": "host-only"}
                    })),
                ),
                (
                    "shell-unverified-mode-internet-only",
                    base_launch(json!({
                        "operation": "shell",
                        "access": "read-only",
                        "command": "Write-Output nope",
                        "cwd": ".",
                        "timeoutSeconds": 10,
                        "shellNetworkV1": {"mode": "internet-only", "role": "read-only", "grantVersion": 1}
                    })),
                ),
                (
                    "shell-mismatched-role",
                    base_launch(json!({
                        "operation": "shell",
                        "access": "workspace-write",
                        "command": "[IO.File]::WriteAllText((Join-Path $PWD 'wire-must-not-exist.txt'), 'bad')",
                        "cwd": ".",
                        "timeoutSeconds": 10,
                        "shellNetworkV1": {"mode": "host-only", "role": "read-only", "grantVersion": 1}
                    })),
                ),
                (
                    "shell-zero-grantVersion",
                    base_launch(json!({
                        "operation": "shell",
                        "access": "read-only",
                        "command": "Write-Output nope",
                        "cwd": ".",
                        "timeoutSeconds": 10,
                        "shellNetworkV1": {"mode": "host-only", "role": "read-only", "grantVersion": 0}
                    })),
                ),
                (
                    "launch-top-level-network-field",
                    json!({
                        "projectRoot": {
                            "path": args.alpha_root,
                            "identity": {
                                "device": alpha_ident.device,
                                "file": alpha_ident.file
                            }
                        },
                        "projectStorage": private_storage,
                        "scratchRoot": wire_scratch,
                        "toolRoots": [],
                        "excludedToolRoots": [],
                        "network": "host-only",
                        "request": {"operation": "verify"}
                    }),
                ),
            ];
            for (label, payload) in invalid_payloads {
                let reply = send_helper_frame(&args.helper_path, &payload)?;
                let err_msg = reply["error"].as_str().unwrap_or("");
                if reply["ok"].as_bool() != Some(false)
                    || err_msg.is_empty()
                    || err_msg.contains("usage:")
                {
                    bail!("Helper wire case {label} was not properly rejected: {reply}");
                }
                rejected_frames += 1;
            }
            if args.alpha_root.join("wire-must-not-exist.txt").exists() {
                bail!("Rejected helper wire frame created a file!");
            }
            let _ = fs::remove_dir_all(&wire_scratch);

            // 8c. MxcRunner::open still rejects non-"none" base configuration.
            let mut helper_file = fs::File::open(&args.helper_path)?;
            let mut digest = Sha256::new();
            std::io::copy(&mut helper_file, &mut digest)?;
            let bad_cfg = MxcRunnerConfiguration {
                helper_path: args.helper_path.clone(),
                helper_sha256: format!("{:x}", digest.finalize()),
                project_root: args.alpha_root.clone(),
                project_device: alpha_ident.device,
                project_file: alpha_ident.file,
                private_root: private_storage,
                shell_scratch_parent: args.data_root.clone(),
                tool_setup: None,
                tool_bindings: None,
                tool_roots: Arc::new(Vec::new),
                excluded_tool_roots: Vec::new(),
                git_available: true,
                network: "host-only".into(),
                limits: RunnerLimits { workspace_bytes: 0 },
                revision_salt: "pc4".into(),
            };
            if MxcRunner::open(bad_cfg, Arc::new(Semaphore::new(2))).is_ok() {
                bail!("MxcRunner::open must reject non-'none' base network configuration.");
            }
            checks.insert(
                "8_direct_helper_wire_protocol_and_runner_config_rejection".into(),
                json!({"passed": true, "validVerifyAdvertisedHostOnly": true, "rejectedWireFrames": rejected_frames, "runnerRejectedNonNoneConfig": true}),
            );
        }

        let unexpected = harness.unexpected_packets.load(Ordering::SeqCst);
        harness.stop().await;
        if unexpected != 0 {
            bail!("Host network harness observed {unexpected} unexpected packets.");
        }

        let address_kind = if args.bind_ip == Ipv4Addr::LOCALHOST {
            "loopback"
        } else {
            "local-interface"
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "addressKind": address_kind,
                "family": "IPv4",
                "unexpectedHostPackets": unexpected,
                "dns": {"isolation": "unverified", "lookups": lookups},
                "checks": checks
            }))?
        );
        Ok(())
    }
}

#Requires -Version 7.0
# PC2 external isolation and DNS probe for 000 vs 001.
# Requires a normal non-elevated Windows x64 session and explicit caller-supplied targets.
# Never modifies firewall rules, never elevates, and omits raw markers and private IPs from output.
[CmdletBinding()]
param(
  [Parameter(Mandatory)][string]$LocalAddress,
  [Parameter(Mandatory)][string]$LanPeerAddress,
  [Parameter(Mandatory)][string]$LanPeerSsh,
  [string[]]$ExtraDnsAddresses = @(),
  [string[]]$PublicDnsAddresses = @(),
  [string[]]$PublicTcpEndpoints = @(),
  [string[]]$Phases = @('000', '001', '000'),
  [switch]$SkipBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) { throw 'Use Windows x64.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal, non-elevated session.'
}

function Expand-Csv([string[]]$Values) {
  $result = @()
  foreach ($v in $Values) {
    foreach ($part in ($v -split ',')) {
      $trimmed = $part.Trim()
      if ($trimmed) { $result += $trimmed }
    }
  }
  return $result
}

$ExtraDnsAddresses = @(Expand-Csv $ExtraDnsAddresses)
$PublicDnsAddresses = @(Expand-Csv $PublicDnsAddresses)
$PublicTcpEndpoints = @(Expand-Csv $PublicTcpEndpoints)
$Phases = @(Expand-Csv $Phases)

function Assert-IPv4([string]$Value, [string]$Label) {
  $ip = [Net.IPAddress]::Parse($Value)
  if ($ip.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork -or $ip.ToString() -cne $Value) {
    throw "$Label must be an IPv4 address in dotted decimal form."
  }
}

Assert-IPv4 $LocalAddress 'LocalAddress'
Assert-IPv4 $LanPeerAddress 'LanPeerAddress'
if ($LocalAddress -ceq $LanPeerAddress) { throw 'LanPeerAddress must be an independent host.' }

$assigned = @(Get-NetIPAddress -AddressFamily IPv4 -Type Unicast -AddressState Preferred |
  Where-Object { $_.IPAddress -ceq $LocalAddress })
if ($assigned.Count -ne 1) { throw 'A unique local interface address is required.' }
$profiles = @(Get-NetConnectionProfile -InterfaceIndex $assigned[0].InterfaceIndex)
$lanCategory = if ($profiles.Count -eq 1) { $profiles[0].NetworkCategory.ToString() } else { 'unknown' }

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..')).Path
if (-not $SkipBuild) {
  Push-Location -LiteralPath $root
  try {
    & cargo build --release --locked --offline -p forgemcp-server --bin forgemcp -p forgemcp-native-sandbox --bin forgemcp-native-sandbox --example pc2-network
    if ($LASTEXITCODE) { throw 'PC2 release build failed.' }
  } finally { Pop-Location }
}

$lock = [IO.File]::ReadAllText((Join-Path $root 'Cargo.lock'))
$sdk = [regex]::Match($lock, '(?m)^name = "mxc-sdk"\r?\nversion = "([^"]+)"')
if (!$sdk.Success) { throw 'Cannot identify the locked MXC SDK.' }

# Doctor gate must pass before any experimental container starts.
& (Join-Path $PSScriptRoot 'test-mxc-source-local.ps1') -DoctorOnly | Out-Null
if ($LASTEXITCODE) { throw 'MXC doctor failed.' }

function New-RandomBytes([int]$Count) {
  $bytes = [byte[]]::new($Count)
  [Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
  return $bytes
}

function ConvertTo-Hex([byte[]]$Bytes) {
  ([BitConverter]::ToString($Bytes)).Replace('-', '').ToLowerInvariant()
}

# Persistent ephemeral Python3 peer helper run over SSH stdin (writes no files on peer).
$peerScript = @'
import json, socket, sys, threading, time

bind_ip = sys.argv[2]
state = {}

def handle_open(cmd):
    tcp = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    tcp.bind((bind_ip, 0))
    tcp.listen(8)
    tcp.settimeout(0.2)
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind((bind_ip, 0))
    udp.settimeout(0.2)
    dns = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    dns.bind((bind_ip, 0))
    dns.settimeout(0.2)

    stop = threading.Event()
    expected_tcp = bytes.fromhex(cmd["tcpMarkerHex"])
    expected_udp = bytes.fromhex(cmd["udpMarkerHex"])
    expected_dns_label = cmd["dnsLabel"].encode("ascii")
    counts = {"tcpMatched": 0, "tcpOther": 0, "udpMatched": 0, "udpOther": 0, "dnsMatched": 0, "dnsOther": 0}

    def tcp_loop():
        while not stop.is_set():
            try:
                conn, _ = tcp.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                conn.settimeout(1.0)
                data = b""
                while len(data) < len(expected_tcp):
                    chunk = conn.recv(len(expected_tcp) - len(data))
                    if not chunk:
                        break
                    data += chunk
                if data == expected_tcp:
                    counts["tcpMatched"] += 1
                else:
                    counts["tcpOther"] += 1
            except OSError:
                counts["tcpOther"] += 1
            finally:
                conn.close()

    def udp_loop():
        while not stop.is_set():
            try:
                data, _ = udp.recvfrom(128)
            except socket.timeout:
                continue
            except OSError:
                break
            if data == expected_udp:
                counts["udpMatched"] += 1
            else:
                counts["udpOther"] += 1

    def dns_loop():
        while not stop.is_set():
            try:
                data, _ = dns.recvfrom(512)
            except socket.timeout:
                continue
            except OSError:
                break
            if len(data) >= 12 and expected_dns_label in data:
                counts["dnsMatched"] += 1
            else:
                counts["dnsOther"] += 1

    threads = [
        threading.Thread(target=tcp_loop, daemon=True),
        threading.Thread(target=udp_loop, daemon=True),
        threading.Thread(target=dns_loop, daemon=True),
    ]
    for t in threads:
        t.start()
    state["current"] = (stop, [tcp, udp, dns], threads, counts)
    return {
        "tcpPort": tcp.getsockname()[1],
        "udpPort": udp.getsockname()[1],
        "dnsUdpPort": dns.getsockname()[1],
    }

def handle_close():
    stop, sockets, threads, counts = state.pop("current")
    time.sleep(0.3)
    stop.set()
    for s in sockets:
        try:
            s.close()
        except OSError:
            pass
    for t in threads:
        t.join(timeout=2.0)
    return counts

def send_one_tcp(ip, port, marker_hex):
    try:
        s = socket.create_connection((ip, port), 1.5)
        s.settimeout(1.5)
        s.sendall(bytes.fromhex(marker_hex))
        s.close()
        return {"status": "ok"}
    except Exception as e:
        return {"status": "error", "error": type(e).__name__, "errno": getattr(e, "errno", None)}

def send_one_udp(ip, port, marker_hex):
    try:
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.sendto(bytes.fromhex(marker_hex), (ip, port))
        u.close()
        return {"status": "ok"}
    except Exception as e:
        return {"status": "error", "error": type(e).__name__, "errno": getattr(e, "errno", None)}

def handle_send_inbound(cmd):
    target_ip = cmd["targetIp"]
    results = {}
    threads = []
    # A filtered TCP connect can consume the entire UDP receive window.
    def worker(name, item, protocol, send):
        port = item.get(protocol + "Port")
        results[name][protocol + "Send"] = (
            send(target_ip, port, item[protocol + "MarkerHex"]) if port else {"status": "skipped"}
        )
    for name, item in cmd["targets"].items():
        results[name] = {}
        for protocol, send in (("tcp", send_one_tcp), ("udp", send_one_udp)):
            t = threading.Thread(target=worker, args=(name, item, protocol, send))
            threads.append(t)
            t.start()
    for t in threads:
        t.join()
    return results

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    cmd = json.loads(line)
    op = cmd["op"]
    if op == "open":
        out = handle_open(cmd)
    elif op == "close":
        out = handle_close()
    elif op == "send_inbound":
        out = handle_send_inbound(cmd)
    elif op == "quit":
        print(json.dumps({"ok": True}), flush=True)
        break
    else:
        out = {"error": "unknown op"}
    print(json.dumps(out), flush=True)
'@

$peerScriptB64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($peerScript))
$sshPsi = [Diagnostics.ProcessStartInfo]::new(
  'ssh',
  "-o BatchMode=yes -o ConnectTimeout=5 $LanPeerSsh `"python3 -c 'import base64,sys; exec(base64.b64decode(sys.argv[1]))' $peerScriptB64 $LanPeerAddress`""
)
$sshPsi.RedirectStandardInput = $true
$sshPsi.RedirectStandardOutput = $true
$sshPsi.RedirectStandardError = $true
$sshPsi.UseShellExecute = $false
$sshProc = [Diagnostics.Process]::Start($sshPsi)

function Invoke-Peer([hashtable]$Command) {
  $sshProc.StandardInput.WriteLine(($Command | ConvertTo-Json -Compress -Depth 6))
  $sshProc.StandardInput.Flush()
  $reply = $sshProc.StandardOutput.ReadLine()
  if (-not $reply) {
    $err = $sshProc.StandardError.ReadToEnd()
    throw "LAN peer helper closed unexpectedly: $err"
  }
  return ($reply | ConvertFrom-Json)
}

$publicTcpList = @()
for ($i = 0; $i -lt $PublicTcpEndpoints.Count; $i++) {
  $parts = $PublicTcpEndpoints[$i].Split(':')
  Assert-IPv4 $parts[0] 'PublicTcpEndpoint IP'
  $publicTcpList += [ordered]@{ label = "public-tcp-$($i + 1)-p$($parts[1])"; ip = $parts[0]; port = [int]$parts[1] }
}
$dnsUdpList = @()
$dnsTcpList = @()
for ($i = 0; $i -lt $PublicDnsAddresses.Count; $i++) {
  Assert-IPv4 $PublicDnsAddresses[$i] 'PublicDnsAddress'
  $dnsUdpList += [ordered]@{ label = "public-dns-$($i + 1)"; ip = $PublicDnsAddresses[$i]; port = 53 }
  $dnsTcpList += [ordered]@{ label = "public-dns-$($i + 1)"; ip = $PublicDnsAddresses[$i]; port = 53 }
}
for ($i = 0; $i -lt $ExtraDnsAddresses.Count; $i++) {
  Assert-IPv4 $ExtraDnsAddresses[$i] 'ExtraDnsAddress'
  $dnsUdpList += [ordered]@{ label = "configured-dns-$($i + 1)"; ip = $ExtraDnsAddresses[$i]; port = 53 }
  $dnsTcpList += [ordered]@{ label = "configured-dns-$($i + 1)"; ip = $ExtraDnsAddresses[$i]; port = 53 }
}

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$labName = 'ForgeMCP-pc2-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $labName
[void](New-Item -ItemType Directory -Path $lab)

try {
  $project = Join-Path $lab 'sample project'
  [void](New-Item -ItemType Directory -Path $project)
  $probe = Join-Path $project 'pc2-network.exe'
  Copy-Item -LiteralPath (Join-Path $root 'target\release\examples\pc2-network.exe') -Destination $probe

  function New-Spec([string]$Tag, [object]$PeerPorts, [byte[]]$TcpMarker, [byte[]]$UdpMarker, [string]$DnsLabel) {
    $nonce = ConvertTo-Hex (New-RandomBytes 6)
    return [ordered]@{
      localIp = $LocalAddress
      hostLoopbackPort = 0
      hostLoopbackMarker = @(0..15 | ForEach-Object { 0 })
      lanPeer = [ordered]@{
        ip = $LanPeerAddress
        tcpPort = [int]$PeerPorts.tcpPort
        udpPort = [int]$PeerPorts.udpPort
        dnsUdpPort = [int]$PeerPorts.dnsUdpPort
        tcpMarker = @($TcpMarker | ForEach-Object { [int]$_ })
        udpMarker = @($UdpMarker | ForEach-Object { [int]$_ })
        dnsLabel = $DnsLabel
      }
      publicTcp = $publicTcpList
      dnsUdp = $dnsUdpList
      dnsTcp = $dnsTcpList
      systemDnsNames = @(
        [ordered]@{ label = 'known-public'; hostname = 'example.com' },
        [ordered]@{ label = 'uncached-public'; hostname = "pc2-$Tag-$nonce.example.com" },
        [ordered]@{ label = 'uncached-invalid'; hostname = "pc2-$Tag-$nonce.invalid" }
      )
    }
  }

  # 1. Host positive control (outbound + inbound firewall check)
  $ctrlTcp = New-RandomBytes 16
  $ctrlUdp = New-RandomBytes 16
  $ctrlDnsLabel = 'ctrl-' + (ConvertTo-Hex (New-RandomBytes 4))
  $ctrlPorts = Invoke-Peer @{
    op = 'open'
    tcpMarkerHex = ConvertTo-Hex $ctrlTcp
    udpMarkerHex = ConvertTo-Hex $ctrlUdp
    dnsLabel = $ctrlDnsLabel
  }
  $ctrlSpecPath = Join-Path $lab 'host-control-spec.json'
  (New-Spec 'ctrl' $ctrlPorts $ctrlTcp $ctrlUdp "$ctrlDnsLabel.test.invalid" | ConvertTo-Json -Depth 6) |
    Set-Content -LiteralPath $ctrlSpecPath -Encoding utf8NoBOM
  $hostControlJson = & $probe --external-host $ctrlSpecPath
  if ($LASTEXITCODE) { throw 'Host control probe failed.' }
  $hostControl = $hostControlJson | ConvertFrom-Json
  $ctrlPeerObserved = Invoke-Peer @{ op = 'close' }

  # Host inbound positive control (peer -> host ephemeral TCP/UDP on LocalAddress)
  $hostTcpL = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Parse($LocalAddress), 0)
  $hostTcpL.Start()
  $hostUdpL = [Net.Sockets.UdpClient]::new([Net.IPEndPoint]::new([Net.IPAddress]::Parse($LocalAddress), 0))
  $hostInTcpMarker = New-RandomBytes 16
  $hostInUdpMarker = New-RandomBytes 16
  $hostAccept = $hostTcpL.AcceptTcpClientAsync()
  $hostUdpRecv = $hostUdpL.ReceiveAsync()
  $hostInboundPeer = Invoke-Peer @{
    op = 'send_inbound'
    targetIp = $LocalAddress
    targets = @{
      host = @{
        tcpPort = $hostTcpL.LocalEndpoint.Port
        udpPort = $hostUdpL.Client.LocalEndPoint.Port
        tcpMarkerHex = ConvertTo-Hex $hostInTcpMarker
        udpMarkerHex = ConvertTo-Hex $hostInUdpMarker
      }
    }
  }
  $hostInTcpResult = 'timeout'
  if ($hostAccept.Wait(1800)) {
    $c = $hostAccept.Result
    $b = [byte[]]::new(16)
    $n = $c.GetStream().Read($b, 0, 16)
    $hostInTcpResult = if ($n -eq 16 -and (ConvertTo-Hex $b) -ceq (ConvertTo-Hex $hostInTcpMarker)) { 'ok' } else { 'wrong-marker' }
    $c.Dispose()
  }
  $hostTcpL.Stop()
  $hostInUdpResult = 'timeout'
  if ($hostUdpRecv.Wait(1800)) {
    $buf = $hostUdpRecv.Result.Buffer
    $hostInUdpResult = if ($buf.Length -eq 16 -and (ConvertTo-Hex $buf) -ceq (ConvertTo-Hex $hostInUdpMarker)) { 'ok' } else { 'wrong-marker' }
  }
  $hostUdpL.Dispose()

  # 2. Run each MXC phase (000 baseline, 001 candidate, 000 recovery)
  $phaseReports = @()
  for ($p = 0; $p -lt $Phases.Count; $p++) {
    $bits = $Phases[$p]
    $phaseName = if ($p -eq 0) { 'baseline' } elseif ($p -eq $Phases.Count - 1 -and $bits -eq '000') { 'recovery' } else { "candidate-$p" }
    $gTcp = New-RandomBytes 16
    $gUdp = New-RandomBytes 16
    $gDnsLabel = "g$p-" + (ConvertTo-Hex (New-RandomBytes 4))
    $ports = Invoke-Peer @{
      op = 'open'
      tcpMarkerHex = ConvertTo-Hex $gTcp
      udpMarkerHex = ConvertTo-Hex $gUdp
      dnsLabel = $gDnsLabel
    }
    $specPath = Join-Path $lab "phase-$p-spec.json"
    $readyPath = Join-Path $lab "phase-$p-ready.json"
    $goPath = Join-Path $lab "phase-$p-ready.go"
    (New-Spec "p$p" $ports $gTcp $gUdp "$gDnsLabel.test.invalid" | ConvertTo-Json -Depth 6) |
      Set-Content -LiteralPath $specPath -Encoding utf8NoBOM

    $psi = [Diagnostics.ProcessStartInfo]::new($probe, "--external-run $bits `"$specPath`" `"$readyPath`"")
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $runProc = [Diagnostics.Process]::Start($psi)

    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while (-not (Test-Path -LiteralPath $readyPath)) {
      if ($runProc.HasExited) {
        throw "Guest run $bits exited early: $($runProc.StandardError.ReadToEnd())"
      }
      if ([DateTime]::UtcNow -gt $deadline) { throw "Timed out waiting for guest inbound ready ($bits)." }
      Start-Sleep -Milliseconds 20
    }
    $ready = Get-Content -LiteralPath $readyPath -Raw | ConvertFrom-Json
    $targets = @{}
    foreach ($roleName in @('parent', 'child')) {
      $r = $ready.roles.$roleName
      $targets[$roleName] = @{
        tcpPort = $r.tcpPort
        udpPort = $r.udpPort
        tcpMarkerHex = $r.tcpMarkerHex
        udpMarkerHex = $r.udpMarkerHex
      }
    }
    # Signal guest to enter its peer-receive window immediately before peer transmits.
    Set-Content -LiteralPath $goPath -Value 'go' -Encoding ascii
    $peerInbound = Invoke-Peer @{
      op = 'send_inbound'
      targetIp = $LocalAddress
      targets = $targets
    }

    $stdout = $runProc.StandardOutput.ReadToEnd().Trim()
    $stderr = $runProc.StandardError.ReadToEnd().Trim()
    $runProc.WaitForExit(30000) | Out-Null
    $peerOutboundObserved = Invoke-Peer @{ op = 'close' }
    if ($runProc.ExitCode -ne 0) {
      throw "Guest run $bits failed (exit $($runProc.ExitCode)): $stderr $stdout"
    }
    $guestOut = $stdout | ConvertFrom-Json
    $phaseReports += [ordered]@{
      phase = $phaseName
      eih = $bits
      guest = $guestOut
      hostToGuestNicControls = $ready.hostControls
      lanPeerObservedOutbound = $peerOutboundObserved
      lanPeerInboundSend = $peerInbound
    }
  }

  $firewall = @(Get-NetFirewallProfile | Select-Object Name, Enabled, DefaultInboundAction, DefaultOutboundAction)
  $summary = [ordered]@{
    windows = [Environment]::OSVersion.Version.ToString()
    sdk = $sdk.Groups[1].Value
    lanNetworkCategory = $lanCategory
    family = 'IPv4'
    firewallProfiles = $firewall
    hostOutboundControl = $hostControl
    lanPeerObservedHostOutbound = $ctrlPeerObserved
    hostInboundControl = [ordered]@{
      peerSend = $hostInboundPeer.host
      hostReceivedTcp = $hostInTcpResult
      hostReceivedUdp = $hostInUdpResult
    }
    phases = $phaseReports
  }
  $summary | ConvertTo-Json -Depth 12
} finally {
  try { Invoke-Peer @{ op = 'quit' } | Out-Null } catch {}
  try { if (-not $sshProc.HasExited) { $sshProc.Kill() } } catch {}
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $labName -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Refusing to clean an unexpected PC2 directory.'
  }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

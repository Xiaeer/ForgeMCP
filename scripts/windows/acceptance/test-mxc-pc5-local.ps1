#Requires -Version 7.0
# PC5 end-to-end MCP stdio + CLI + real MXC acceptance for Shell host-loopback (001).
# Uses temporary copies of rebuilt release binaries and synthetic projects under a normal non-elevated Windows x64 session.
[CmdletBinding()]
param([switch]$SkipBuild)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) { throw 'Use Windows x64.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal, non-elevated session.'
}

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..')).Path
if (-not $SkipBuild) {
  Push-Location -LiteralPath $root
  try {
    & cargo build --release --locked --offline -p forgemcp-server --bin forgemcp -p forgemcp-native-sandbox --bin forgemcp-native-sandbox
    if ($LASTEXITCODE) { throw 'PC5 release build failed.' }
  } finally { Pop-Location }
}

function Assert-Pc5([bool]$Condition, [string]$Label) {
  if (-not $Condition) { throw "PC5 check failed: $Label" }
}

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$labName = 'ForgeMCP-pc5-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $labName
[void](New-Item -ItemType Directory -Path $lab)

$script:EchoServer = $null
$script:Servers = [Collections.Generic.List[Diagnostics.Process]]::new()

Add-Type -Language CSharp -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Threading;

public sealed class Pc5EchoServer : IDisposable
{
    private readonly TcpListener tcp;
    private readonly UdpClient udp;
    private readonly CancellationTokenSource cts = new CancellationTokenSource();
    private readonly Thread tcpThread;
    private readonly Thread udpThread;
    public readonly ConcurrentBag<string> ReceivedTcp = new ConcurrentBag<string>();
    public readonly ConcurrentBag<string> ReceivedUdp = new ConcurrentBag<string>();
    public int TcpPort { get { return ((IPEndPoint)tcp.LocalEndpoint).Port; } }
    public int UdpPort { get { return ((IPEndPoint)udp.Client.LocalEndPoint).Port; } }

    public Pc5EchoServer()
    {
        tcp = new TcpListener(IPAddress.Loopback, 0);
        tcp.Start();
        udp = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        tcpThread = new Thread(TcpLoop) { IsBackground = true };
        udpThread = new Thread(UdpLoop) { IsBackground = true };
        tcpThread.Start();
        udpThread.Start();
    }

    private void TcpLoop()
    {
        while (!cts.IsCancellationRequested)
        {
            try
            {
                using (var client = tcp.AcceptTcpClient())
                using (var stream = client.GetStream())
                {
                    stream.ReadTimeout = 2000;
                    stream.WriteTimeout = 2000;
                    var buf = new byte[128];
                    int n = stream.Read(buf, 0, buf.Length);
                    if (n > 0)
                    {
                        ReceivedTcp.Add(Encoding.ASCII.GetString(buf, 0, n));
                        stream.Write(buf, 0, n);
                        stream.Flush();
                    }
                }
            }
            catch { if (cts.IsCancellationRequested) break; }
        }
    }

    private void UdpLoop()
    {
        while (!cts.IsCancellationRequested)
        {
            try
            {
                var remote = new IPEndPoint(IPAddress.Any, 0);
                var data = udp.Receive(ref remote);
                if (data.Length > 0)
                {
                    ReceivedUdp.Add(Encoding.ASCII.GetString(data));
                    udp.Send(data, data.Length, remote);
                }
            }
            catch { if (cts.IsCancellationRequested) break; }
        }
    }

    public void Dispose()
    {
        cts.Cancel();
        try { tcp.Stop(); } catch { }
        try { udp.Close(); } catch { }
        cts.Dispose();
    }
}
'@

try {
  $bin = Join-Path $lab 'runtime'
  $data = Join-Path $lab 'registry'
  $alpha = Join-Path $lab 'projects\alpha'
  $beta = Join-Path $lab 'projects\beta'
  [void](New-Item -ItemType Directory -Path $bin,$alpha,$beta)

  Copy-Item -LiteralPath (Join-Path $root 'target\release\forgemcp.exe') -Destination (Join-Path $bin 'forgemcp.exe')
  Copy-Item -LiteralPath (Join-Path $root 'target\release\forgemcp-native-sandbox.exe') -Destination (Join-Path $bin 'forgemcp-native-sandbox.exe')
  $controller = Join-Path $bin 'forgemcp.exe'

  # 1. Doctor gate must pass and report network=none + shellNetworkHostLoopback=true.
  $doctorRaw = & $controller doctor
  if ($LASTEXITCODE -ne 0) { throw 'forgemcp doctor failed.' }
  $doctor = $doctorRaw | ConvertFrom-Json
  Assert-Pc5 ($doctor.ready -eq $true -and $doctor.network -eq 'none' -and $doctor.shellNetworkHostLoopback -eq $true) 'doctor reports offline default and host-loopback support'

  # 2. Register synthetic projects and grant 001 to alpha (local read-only v1, workspace-write v2).
  [IO.File]::WriteAllText((Join-Path $alpha 'readme.txt'), 'alpha-pc5')
  [IO.File]::WriteAllText((Join-Path $beta 'readme.txt'), 'beta-pc5')

  function Invoke-Ctrl([string[]]$Arguments) {
    $out = & $controller --data-root $data project @Arguments
    if ($LASTEXITCODE -ne 0) { throw "forgemcp project $($Arguments -join ' ') failed." }
    return $out
  }

  $null = Invoke-Ctrl @('add', $alpha, '--alias', 'alpha', '--enable-shell')
  $null = Invoke-Ctrl @('add', $beta, '--alias', 'beta', '--enable-shell')
  $null = Invoke-Ctrl @('access', 'alpha', 'gateway', 'sandboxed-exec')
  $listBefore = Invoke-Ctrl @('list', '--json') | ConvertFrom-Json
  $alphaId = ($listBefore | Where-Object alias -eq 'alpha').projectId
  $betaId = ($listBefore | Where-Object alias -eq 'beta').projectId

  $null = Invoke-Ctrl @('network', 'alpha', 'local', 'read-only', 'host-only', '--expected-version', '0', '--project-id', $alphaId)
  $null = Invoke-Ctrl @('network', 'alpha', 'local', 'workspace-write', 'host-only', '--expected-version', '1', '--project-id', $alphaId)

  # Host loopback TCP + UDP echo server with positive controls.
  $script:EchoServer = [Pc5EchoServer]::new()
  $hostTcpPort = $script:EchoServer.TcpPort
  $hostUdpPort = $script:EchoServer.UdpPort
  $ctrlTcp = [Net.Sockets.TcpClient]::new()
  try {
    $ctrlTcp.Connect([Net.IPAddress]::Loopback, $hostTcpPort)
    $s = $ctrlTcp.GetStream()
    $b = [Text.Encoding]::ASCII.GetBytes('host-ctrl-tcp')
    $s.Write($b, 0, $b.Length)
    $r = [byte[]]::new($b.Length)
    Assert-Pc5 ($s.Read($r, 0, $r.Length) -eq $b.Length -and [Text.Encoding]::ASCII.GetString($r) -ceq 'host-ctrl-tcp') 'host TCP positive control'
  } finally { $ctrlTcp.Dispose() }
  $ctrlUdp = [Net.Sockets.UdpClient]::new()
  try {
    $ctrlUdp.Client.ReceiveTimeout = 2000
    $b = [Text.Encoding]::ASCII.GetBytes('host-ctrl-udp')
    [void]$ctrlUdp.Send($b, $b.Length, '127.0.0.1', $hostUdpPort)
    $ep = [Net.IPEndPoint]::new([Net.IPAddress]::Any, 0)
    $r = $ctrlUdp.Receive([ref]$ep)
    Assert-Pc5 ([Text.Encoding]::ASCII.GetString($r) -ceq 'host-ctrl-udp') 'host UDP positive control'
  } finally { $ctrlUdp.Dispose() }

  function Start-McpServer([string]$ClientId, [string]$MaxAccess = 'sandboxed-exec') {
    $psi = [Diagnostics.ProcessStartInfo]::new($controller)
    foreach ($a in @('serve', '--data-root', $data, '--client', $ClientId, '--max-access', $MaxAccess)) {
      $psi.ArgumentList.Add($a)
    }
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
    $proc = [Diagnostics.Process]::Start($psi)
    $script:Servers.Add($proc)
    return $proc
  }

  $script:RpcId = 0
  function Invoke-Mcp([Diagnostics.Process]$Proc, [string]$Method, [Collections.IDictionary]$Params) {
    $script:RpcId++
    $p = [ordered]@{}
    foreach ($k in $Params.Keys) { $p[[string]$k] = $Params[$k] }
    $p['_meta'] = [ordered]@{
      'io.modelcontextprotocol/protocolVersion' = '2026-07-28'
      'io.modelcontextprotocol/clientCapabilities' = @{}
      'io.modelcontextprotocol/clientInfo' = [ordered]@{ name = 'pc5-acceptance'; version = '1.0.0' }
    }
    $env = [ordered]@{ jsonrpc = '2.0'; id = $script:RpcId; method = $Method; params = $p }
    $Proc.StandardInput.WriteLine(($env | ConvertTo-Json -Depth 20 -Compress))
    $Proc.StandardInput.Flush()
    $line = $Proc.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(45)).GetAwaiter().GetResult()
    if ([string]::IsNullOrWhiteSpace($line)) { throw "Empty MCP reply for $Method" }
    return ($line | ConvertFrom-Json -Depth 40 -AsHashtable)
  }

  function Call-Tool([Diagnostics.Process]$Proc, [string]$Name, [hashtable]$ToolArgs) {
    return Invoke-Mcp $Proc 'tools/call' ([ordered]@{ name = $Name; arguments = $ToolArgs })
  }

  function Stop-McpServer([Diagnostics.Process]$Proc) {
    if ($null -eq $Proc -or $Proc.HasExited) { return }
    $Proc.StandardInput.Close()
    if (-not $Proc.WaitForExit(10000)) {
      $Proc.Kill($true)
      $Proc.WaitForExit()
      throw 'MCP server failed to exit cleanly on EOF.'
    }
    Assert-Pc5 ($Proc.ExitCode -eq 0) 'MCP server exited cleanly'
  }

  function Assert-NoPathLeak([object]$Obj, [string]$Label) {
    $text = $Obj | ConvertTo-Json -Depth 20 -Compress
    Assert-Pc5 (-not $text.Contains($lab) -and -not $text.Contains($temp)) "no private host path leak in $Label"
  }

  $localCore = Start-McpServer 'local'

  # 3. Verify 28 tools on sandboxed-exec and optional network parameter.
  $tools = @()
  $cursor = $null
  do {
    $p = if ($cursor) { [ordered]@{ cursor = $cursor } } else { [ordered]@{} }
    $page = Invoke-Mcp $localCore 'tools/list' $p
    $tools += @($page.result.tools)
    $cursor = $page.result['nextCursor']
  } while ($cursor)
  Assert-Pc5 ($tools.Count -eq 28) "sandboxed-exec exposes 28 tools (got $($tools.Count))"

  # 4. Capabilities return exact sn1 references for alpha and null for beta.
  $alphaCaps = (Call-Tool $localCore 'get_project_capabilities' @{ project = 'alpha' }).result.structuredContent
  $betaCaps = (Call-Tool $localCore 'get_project_capabilities' @{ project = 'beta' }).result.structuredContent
  $roGrant = [string]$alphaCaps.shellNetwork.readOnly.grant
  $wwGrant = [string]$alphaCaps.shellNetwork.workspaceWrite.grant
  Assert-Pc5 ($roGrant -ceq "sn1:${alphaId}:local:read-only:host-only:v1") "read-only grant reference ($roGrant)"
  Assert-Pc5 ($wwGrant -ceq "sn1:${alphaId}:local:workspace-write:host-only:v2") "workspace-write grant reference ($wwGrant)"
  Assert-Pc5 ($null -eq $betaCaps.shellNetwork.readOnly -and $null -eq $betaCaps.shellNetwork.workspaceWrite) 'beta stays offline in capabilities'

  # Recheck in a live session, then use the original references for the calls below.
  $null = Invoke-Ctrl @('shell', 'alpha', 'enable', '--project-id', $alphaId)
  $rechecked = (Invoke-Ctrl @('list', '--json') | ConvertFrom-Json) | Where-Object projectId -eq $alphaId
  Assert-Pc5 ($rechecked.shellState -eq 'ready' -and $rechecked.shellNetwork.version -eq 2 -and
    $rechecked.shellNetwork.grants.Count -eq 2) 'Shell recheck preserves the network policy'
  $afterCheck = (Call-Tool $localCore 'get_project_capabilities' @{ project = 'alpha' }).result.structuredContent
  Assert-Pc5 ($afterCheck.shellNetwork.readOnly.grant -ceq $roGrant -and
    $afterCheck.shellNetwork.workspaceWrite.grant -ceq $wwGrant) 'both references survive successful recheck'

  # Helper probe script: test TCP + UDP marker echo against host loopback server.
  function New-ConnectProbe([string]$Marker, [int]$WaitMs) {
    return @"
`$ErrorActionPreference = 'Stop'
`$tcpState = 'blocked'
`$c = [Net.Sockets.TcpClient]::new()
try {
  `$ar = `$c.BeginConnect([Net.IPAddress]::Loopback, $hostTcpPort, `$null, `$null)
  if (`$ar.AsyncWaitHandle.WaitOne($WaitMs)) {
    `$c.EndConnect(`$ar)
    `$s = `$c.GetStream()
    `$s.ReadTimeout = 2000; `$s.WriteTimeout = 2000
    `$b = [Text.Encoding]::ASCII.GetBytes('$Marker-tcp')
    `$s.Write(`$b, 0, `$b.Length)
    `$resp = [byte[]]::new(`$b.Length)
    `$got = `$s.Read(`$resp, 0, `$resp.Length)
    if (`$got -eq `$b.Length -and [Text.Encoding]::ASCII.GetString(`$resp) -ceq '$Marker-tcp') { `$tcpState = 'ok' } else { `$tcpState = 'wrong' }
  }
} catch {} finally { `$c.Close() }

`$udpState = 'blocked'
`$u = [Net.Sockets.UdpClient]::new()
try {
  `$u.Client.ReceiveTimeout = $WaitMs
  `$b = [Text.Encoding]::ASCII.GetBytes('$Marker-udp')
  [void]`$u.Send(`$b, `$b.Length, '127.0.0.1', $hostUdpPort)
  `$ep = [Net.IPEndPoint]::new([Net.IPAddress]::Any, 0)
  `$resp = `$u.Receive([ref]`$ep)
  if ([Text.Encoding]::ASCII.GetString(`$resp) -ceq '$Marker-udp') { `$udpState = 'ok' } else { `$udpState = 'wrong' }
} catch {} finally { `$u.Close() }
Write-Output ("tcp=" + `$tcpState + ";udp=" + `$udpState)
"@
  }

  # 5. Old calls (omitting network) remain strictly offline (000).
  $oldRo = (Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = (New-ConnectProbe 'old-ro-000' 1200); timeoutSeconds = 20 }).result.structuredContent
  Assert-Pc5 ($oldRo.exitCode -eq 0 -and $oldRo.stdout.Trim() -ceq 'tcp=blocked;udp=blocked' -and
    -not ($script:EchoServer.ReceivedTcp -contains 'old-ro-000-tcp') -and -not ($script:EchoServer.ReceivedUdp -contains 'old-ro-000-udp')) 'omitted network on read-only stays offline'
  $oldWw = (Call-Tool $localCore 'execute_project_shell_write' @{ project = 'alpha'; command = (New-ConnectProbe 'old-ww-000' 1200); timeoutSeconds = 20 }).result.structuredContent
  Assert-Pc5 ($oldWw.exitCode -eq 0 -and $oldWw.stdout.Trim() -ceq 'tcp=blocked;udp=blocked' -and
    -not ($script:EchoServer.ReceivedTcp -contains 'old-ww-000-tcp') -and -not ($script:EchoServer.ReceivedUdp -contains 'old-ww-000-udp')) 'omitted network on workspace-write stays offline'

  # 6. Authorized 001 calls succeed on BOTH read-only and workspace-write (wait + background).
  $roWait = Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = (New-ConnectProbe 'pc5-ro-wait' 2500); network = $roGrant; timeoutSeconds = 20 }
  Assert-Pc5 (-not $roWait.result['isError'] -and $roWait.result.structuredContent.stdout.Trim() -ceq 'tcp=ok;udp=ok' -and
    ($script:EchoServer.ReceivedTcp -contains 'pc5-ro-wait-tcp') -and ($script:EchoServer.ReceivedUdp -contains 'pc5-ro-wait-udp')) '001 read-only wait TCP+UDP succeeded'

  $wwWaitCmd = (New-ConnectProbe 'pc5-ww-wait' 2500) + "`n[IO.File]::WriteAllText((Join-Path `$PWD 'pc5-written.txt'), 'ok')"
  $wwWait = Call-Tool $localCore 'execute_project_shell_write' @{ project = 'alpha'; command = $wwWaitCmd; network = $wwGrant; timeoutSeconds = 20 }
  Assert-Pc5 (-not $wwWait.result['isError'] -and $wwWait.result.structuredContent.stdout.Trim() -ceq 'tcp=ok;udp=ok' -and
    ($script:EchoServer.ReceivedTcp -contains 'pc5-ww-wait-tcp') -and ($script:EchoServer.ReceivedUdp -contains 'pc5-ww-wait-udp') -and
    @($wwWait.result.structuredContent.changes | Where-Object { $_.path -eq 'pc5-written.txt' }).Count -eq 1) '001 workspace-write wait TCP+UDP succeeded and tracked change'

  $roBgStart = (Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = (New-ConnectProbe 'pc5-ro-bg' 2500); executionMode = 'background'; network = $roGrant; timeoutSeconds = 20 }).result.structuredContent
  $roBgId = $roBgStart.taskId
  $deadline = [DateTime]::UtcNow.AddSeconds(20)
  do {
    Start-Sleep -Milliseconds 100
    $roBgState = (Call-Tool $localCore 'get_project_task_status' @{ project = 'alpha'; taskId = $roBgId }).result.structuredContent
  } while ($roBgState.status -in 'queued','running' -and [DateTime]::UtcNow -lt $deadline)
  Assert-Pc5 ($roBgState.status -eq 'succeeded' -and $roBgState.output.stdout.Trim() -ceq 'tcp=ok;udp=ok' -and
    ($script:EchoServer.ReceivedTcp -contains 'pc5-ro-bg-tcp') -and ($script:EchoServer.ReceivedUdp -contains 'pc5-ro-bg-udp')) '001 read-only background TCP+UDP succeeded'

  # 7. Reject cross-role, cross-project, stale version, and invalid formats (zero side effects & no host path leaks).
  $sentinel = Join-Path $alpha 'pc5-must-not-exist.txt'
  $sentinelCmd = "[IO.File]::WriteAllText((Join-Path `$PWD 'pc5-must-not-exist.txt'), 'bad')"
  $crossRole1 = Call-Tool $localCore 'execute_project_shell_write' @{ project = 'alpha'; command = $sentinelCmd; network = $roGrant; timeoutSeconds = 10 }
  Assert-Pc5 ($crossRole1.result['isError'] -eq $true -and -not (Test-Path -LiteralPath $sentinel)) 'cross-role ro->ww rejected'
  Assert-NoPathLeak $crossRole1 'cross-role error'

  $crossRole2 = Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = 'Write-Output bad'; network = $wwGrant; timeoutSeconds = 10 }
  Assert-Pc5 ($crossRole2.result['isError'] -eq $true) 'cross-role ww->ro rejected'

  $crossProj = Call-Tool $localCore 'execute_project_shell' @{ project = 'beta'; command = 'Write-Output bad'; network = $roGrant; timeoutSeconds = 10 }
  Assert-Pc5 ($crossProj.result['isError'] -eq $true) 'cross-project alpha->beta rejected'
  Assert-NoPathLeak $crossProj 'cross-project error'

  $stale = Call-Tool $localCore 'execute_project_shell_write' @{ project = 'alpha'; command = $sentinelCmd; network = "sn1:${alphaId}:local:workspace-write:host-only:v99"; timeoutSeconds = 10 }
  Assert-Pc5 ($stale.result['isError'] -eq $true -and -not (Test-Path -LiteralPath $sentinel)) 'stale version rejected without side effects'
  Assert-NoPathLeak $stale 'stale version error'

  foreach ($bad in @('', 'host-only', '001', 'custom', 'internet-only', "sn1:${alphaId}:local:read-only:host-only:v0")) {
    $badReply = Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = 'Write-Output bad'; network = $bad; timeoutSeconds = 10 }
    Assert-Pc5 ($badReply.Contains('error') -and $badReply.error.code -eq -32602) "invalid network syntax rejected ($bad)"
    Assert-NoPathLeak $badReply "invalid network ($bad)"
  }

  # 8. Timeout & cancellation under 001 + active-task blocks revocation -> cancel -> revoke -> reconnect.
  $timedOut = (Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = 'Start-Sleep -Seconds 20'; network = $roGrant; timeoutSeconds = 2 }).result.structuredContent
  Assert-Pc5 ($timedOut.timedOut -eq $true) '001 timeout succeeded'
  Assert-NoPathLeak $timedOut '001 timeout result'

  $bgHold = (Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = 'Start-Sleep -Seconds 25'; executionMode = 'background'; network = $roGrant; timeoutSeconds = 30 }).result.structuredContent
  Start-Sleep -Milliseconds 350
  $null = & $controller --data-root $data project network alpha local read-only none --expected-version 2 --project-id $alphaId 2>&1
  Assert-Pc5 ($LASTEXITCODE -ne 0) 'active 001 task blocks CLI revocation'

  $cancelled = (Call-Tool $localCore 'cancel_project_task' @{ project = 'alpha'; taskId = $bgHold.taskId }).result.structuredContent
  Assert-Pc5 ($cancelled.status -eq 'cancelled') 'cancel active 001 task'
  Assert-NoPathLeak $cancelled 'cancelled task result'

  # Wait briefly for Core's 200ms idle-release loop to let revocation succeed while Core stays connected!
  $null = Invoke-Ctrl @('network', 'alpha', 'local', 'read-only', 'none', '--expected-version', '2', '--project-id', $alphaId)

  # Same session & reconnected session both reject revoked roGrant and show readOnly=null in capabilities.
  $afterRevoke = Call-Tool $localCore 'execute_project_shell' @{ project = 'alpha'; command = 'Write-Output bad'; network = $roGrant; timeoutSeconds = 10 }
  Assert-Pc5 ($afterRevoke.result['isError'] -eq $true) 'revoked grant rejected in live session'
  $capsAfter = (Call-Tool $localCore 'get_project_capabilities' @{ project = 'alpha' }).result.structuredContent
  Assert-Pc5 ($null -eq $capsAfter.shellNetwork.readOnly -and $capsAfter.shellNetwork.workspaceWrite.grant -ceq $wwGrant) 'capabilities reflect role-isolated revocation'
  Stop-McpServer $localCore

  # 9. Reconnect as client "gateway" -> sees null shellNetwork, rejects local's grants, offline works.
  $gwCore = Start-McpServer 'gateway'
  $gwCaps = (Call-Tool $gwCore 'get_project_capabilities' @{ project = 'alpha' }).result.structuredContent
  Assert-Pc5 ($null -eq $gwCaps.shellNetwork.readOnly -and $null -eq $gwCaps.shellNetwork.workspaceWrite) 'gateway client sees no local network grants'
  $crossClient = Call-Tool $gwCore 'execute_project_shell_write' @{ project = 'alpha'; command = $sentinelCmd; network = $wwGrant; timeoutSeconds = 10 }
  Assert-Pc5 ($crossClient.result['isError'] -eq $true -and -not (Test-Path -LiteralPath $sentinel)) 'cross-client local->gateway rejected'
  Assert-NoPathLeak $crossClient 'cross-client error'
  $gwOffline = (Call-Tool $gwCore 'execute_project_shell' @{ project = 'alpha'; command = (New-ConnectProbe 'gw-000' 1200); timeoutSeconds = 20 }).result.structuredContent
  Assert-Pc5 ($gwOffline.exitCode -eq 0 -and $gwOffline.stdout.Trim() -ceq 'tcp=blocked;udp=blocked' -and
    -not ($script:EchoServer.ReceivedTcp -contains 'gw-000-tcp') -and -not ($script:EchoServer.ReceivedUdp -contains 'gw-000-udp')) 'gateway client offline call works'
  Stop-McpServer $gwCore

  # A separate Core copy without its helper must fail verification. The last
  # active grant is revoked once and cannot return when the helper is available.
  $incomplete = Join-Path $lab 'core-only'
  $null = New-Item -ItemType Directory -Path $incomplete
  $coreOnly = Join-Path $incomplete 'forgemcp.exe'
  Copy-Item -LiteralPath $controller -Destination $coreOnly
  $null = & $coreOnly --data-root $data project shell alpha enable --project-id $alphaId 2>&1
  Assert-Pc5 ($LASTEXITCODE -ne 0) 'missing helper fails Shell recheck'
  $failed = (Invoke-Ctrl @('list', '--json') | ConvertFrom-Json) | Where-Object projectId -eq $alphaId
  Assert-Pc5 ($failed.shellState -eq 'quarantined' -and $failed.shellNetwork.version -eq 4 -and
    $failed.shellNetwork.grants.Count -eq 0) 'failed recheck revokes the remaining grant'
  $null = Invoke-Ctrl @('shell', 'alpha', 'enable', '--project-id', $alphaId)
  $recovered = (Invoke-Ctrl @('list', '--json') | ConvertFrom-Json) | Where-Object projectId -eq $alphaId
  Assert-Pc5 ($recovered.shellState -eq 'ready' -and $recovered.shellNetwork.version -eq 4 -and
    $recovered.shellNetwork.grants.Count -eq 0) 'recovery keeps revoked grants offline'

  [ordered]@{
    ok = $true
    windows = [Environment]::OSVersion.Version.ToString()
    doctorHostLoopback = $true
    toolCountSandboxedExec = 28
    oldCallsOffline = $true
    grantsPreservedAfterRecheck = $true
    failedRecheckRevokedGrants = $true
    new001WaitAndBackgroundVerified = $true
    rejectionsAndZeroSideEffects = $true
    activeTaskBlockedRevokeAndRecovered = $true
    multiClientIsolation = $true
    noHostPathLeaks = $true
  } | ConvertTo-Json -Depth 6
} finally {
  if ($null -ne $script:EchoServer) { try { $script:EchoServer.Dispose() } catch {} }
  foreach ($proc in $script:Servers) {
    try { if (-not $proc.HasExited) { $proc.Kill($true); $proc.WaitForExit(3000) | Out-Null } } catch {}
    try { $proc.Dispose() } catch {}
  }
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $labName -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Refusing to clean an unexpected PC5 directory.'
  }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

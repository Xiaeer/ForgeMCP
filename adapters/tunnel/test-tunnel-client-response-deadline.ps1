#Requires -Version 7.0

[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string]$TunnelClient,

  # Diagnostic mode for the known 0.0.13 failure, not a repaired-client gate.
  [switch]$ExpectRetiredIdFailure
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") { throw "This Tunnel stdio regression is Windows-only." }
$client = (Get-Item -LiteralPath ([IO.Path]::GetFullPath($TunnelClient)) -ErrorAction Stop).FullName
if (-not (Test-Path -LiteralPath $client -PathType Leaf)) { throw "TunnelClient must be an existing executable." }
$workspace = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot "..\..")).TrimEnd('\')

# A private loopback control plane supplies response_timeout on the poll envelope.
# dev proxy's ingress response timeout does not exercise this deadline path.
if (-not ("ForgeMcp.TunnelDeadlineProbe.ControlPlane" -as [type])) {
  Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using System.Collections.Concurrent;
namespace ForgeMcp.TunnelDeadlineProbe {
  public sealed class ControlPlane : IDisposable {
    public readonly ConcurrentQueue<string> Responses = new ConcurrentQueue<string>();
    public readonly ConcurrentQueue<string> Errors = new ConcurrentQueue<string>();
    readonly object gate = new object();
    readonly TcpListener listener = new TcpListener(IPAddress.Loopback, 0);
    readonly ConcurrentDictionary<TcpClient, byte> clients = new ConcurrentDictionary<TcpClient, byte>();
    volatile bool stopping;
    int stage;
    DateTime firstSent;
    public int Start() {
      listener.Start();
      Task.Run(async () => {
        while (!stopping) {
          try {
            var client = await listener.AcceptTcpClientAsync();
            clients.TryAdd(client, 0);
            _ = Task.Run(() => Handle(client));
          } catch (Exception error) { if (!stopping) Errors.Enqueue(error.Message); }
        }
      });
      return ((IPEndPoint)listener.LocalEndpoint).Port;
    }
    public void Dispose() {
      stopping = true;
      listener.Stop();
      foreach (var client in clients.Keys) client.Dispose();
    }
    bool HasResponse(int index) {
      string pattern = "\"request_id\"\\s*:\\s*\"cmd_deadline_probe_" + index + "\"";
      foreach (var body in Responses) if (Regex.IsMatch(body, pattern)) return true;
      return false;
    }
    static string Command(int id, string name, string marker, string timeout, int index) {
      return "{\"commands\":[{\"request_id\":\"cmd_deadline_probe_" + index +
        "\",\"shard_token\":\"local-probe-only\",\"command_type\":\"jsonrpc\",\"channel\":\"main\",\"created_at\":\"" + DateTime.UtcNow.ToString("O") +
        "\",\"response_timeout\":\"" + timeout + "\",\"headers\":{},\"jsonrpc\":{\"jsonrpc\":\"2.0\",\"id\":" + id +
        ",\"method\":\"tools/call\",\"params\":{\"name\":\"" + name + "\",\"arguments\":{\"marker\":\"" + marker +
        "\"},\"_meta\":{\"io.modelcontextprotocol/protocolVersion\":\"2026-07-28\",\"io.modelcontextprotocol/clientCapabilities\":{},\"io.modelcontextprotocol/clientInfo\":{\"name\":\"deadline-regression\",\"version\":\"1\"}}}}}]}";
    }
    void Handle(TcpClient client) {
      try {
        using (client) using (var stream = client.GetStream()) using (var reader = new StreamReader(stream, Encoding.UTF8, false, 8192, true)) {
          stream.ReadTimeout = 5000;
          stream.WriteTimeout = 5000;
          string requestLine = reader.ReadLine();
          if (requestLine == null) return;
          int contentLength = 0;
          string header;
          while (!String.IsNullOrEmpty(header = reader.ReadLine())) {
            if (header.StartsWith("Content-Length:", StringComparison.OrdinalIgnoreCase)) Int32.TryParse(header.Substring(15).Trim(), out contentLength);
          }
          // Fixture JSON is ASCII, so its character and UTF-8 byte lengths agree.
          string requestBody = "";
          if (contentLength > 0) {
            char[] body = new char[contentLength];
            int offset = 0;
            while (offset < body.Length) { int n = reader.Read(body, offset, body.Length - offset); if (n == 0) break; offset += n; }
            requestBody = new string(body, 0, offset);
          }
          int code = 200;
          string response = "{}";
          if (requestLine.Contains("/response")) {
            Responses.Enqueue(requestBody);
            // The response-post acknowledgement must be HTTP 200, not 204.
          } else if (requestLine.Contains("/poll")) {
            lock (gate) {
              if (stage == 0) { firstSent = DateTime.UtcNow; response = Command(0, "probe_no_response", "original", "300ms", 0); stage++; }
              else if (stage == 1 && DateTime.UtcNow - firstSent > TimeSpan.FromMilliseconds(1200)) { response = Command(0, "probe_ok", "after-timeout-0-first", "3s", 1); stage++; }
              else if (stage == 2 && HasResponse(1)) { response = Command(1, "probe_release_late", "independent-id-1", "3s", 2); stage++; }
              else if (stage == 3 && HasResponse(2)) { response = Command(0, "probe_ok", "after-timeout-0-second", "3s", 3); stage++; }
              else if (stage == 4 && HasResponse(3)) { response = Command(2, "probe_ok", "independent-id-2", "3s", 4); stage++; }
              else { code = 204; response = ""; }
            }
            if (code == 204) Thread.Sleep(50);
          } else {
            response = "{\"id\":\"tunnel_22222222222222222222222222222222\",\"name\":\"local-deadline-probe\"}";
          }
          byte[] bytes = Encoding.UTF8.GetBytes(response);
          string status = code == 204 ? "204 No Content" : "200 OK";
          byte[] headers = Encoding.ASCII.GetBytes("HTTP/1.1 " + status + "\r\nContent-Type: application/json\r\nContent-Length: " + bytes.Length + "\r\nConnection: close\r\n\r\n");
          stream.Write(headers, 0, headers.Length);
          if (bytes.Length > 0) stream.Write(bytes, 0, bytes.Length);
          stream.Flush();
        }
      } catch (Exception error) { if (!stopping) Errors.Enqueue(error.Message); }
      finally { byte ignored; clients.TryRemove(client, out ignored); }
    }
  }
}
'@
}

function Invoke-DeadlineScenario([bool]$LateResponse) {
  $probeRoot = Join-Path $workspace (".tmp-tunnel-deadline-probe-" + [Guid]::NewGuid().ToString("N"))
  $process = $null
  $started = $false
  $plane = $null
  $stdoutTask = $null
  $stderrTask = $null
  $scenario = if ($LateResponse) { "late-response" } else { "no-response" }
  try {
    [void][IO.Directory]::CreateDirectory($probeRoot)
    $trace = Join-Path $probeRoot "received.jsonl"
    $stub = Join-Path $probeRoot "stdio-stub.ps1"
    $stubText = @'
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$lateId = $null
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $request = $line | ConvertFrom-Json -AsHashtable -Depth 30
  if (-not $request.ContainsKey("id")) { continue }
  $name = $request.params.name
  $marker = $request.params.arguments.marker
  [IO.File]::AppendAllText('__TRACE__', ((@{ id = $request.id; name = $name; marker = $marker } | ConvertTo-Json -Compress) + [Environment]::NewLine), [Text.UTF8Encoding]::new($false))
  if ($name -eq "probe_no_response") { $lateId = $request.id; continue }
  if (__LATE__ -and $name -eq "probe_release_late" -and $null -ne $lateId) {
    [Console]::Out.WriteLine((@{ jsonrpc = "2.0"; id = $lateId; result = @{ content = @(@{ type = "text"; text = "late-original-result" }) } } | ConvertTo-Json -Depth 15 -Compress))
    $lateId = $null
  }
  [Console]::Out.WriteLine((@{ jsonrpc = "2.0"; id = $request.id; result = @{ content = @(@{ type = "text"; text = $marker }) } } | ConvertTo-Json -Depth 15 -Compress))
  [Console]::Out.Flush()
}
'@
    $lateLiteral = if ($LateResponse) { '$true' } else { '$false' }
    $stubText = $stubText.Replace('__TRACE__', $trace.Replace("'", "''")).Replace('__LATE__', $lateLiteral)
    [IO.File]::WriteAllText($stub, $stubText, [Text.UTF8Encoding]::new($false))
    $profiles = Join-Path $probeRoot "profiles"
    [void][IO.Directory]::CreateDirectory($profiles)
    $logFile = Join-Path $probeRoot "client.jsonl"
    $plane = [ForgeMcp.TunnelDeadlineProbe.ControlPlane]::new()
    $port = $plane.Start()
    $command = '"{0}" -NoLogo -NoProfile -NonInteractive -File "{1}"' -f (Join-Path $PSHOME "pwsh.exe").Replace('\', '/'), $stub.Replace('\', '/')
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $client
    foreach ($argument in @(
        "run", "--profile-dir", $profiles,
        "--control-plane.base-url", "http://127.0.0.1:$port",
        "--control-plane.tunnel-id", "tunnel_22222222222222222222222222222222",
        "--control-plane.api-key", "env:FORGEMCP_DEADLINE_PROBE_TOKEN",
        "--mcp.command", "command=$command,channel=main",
        "--health.listen-addr", "127.0.0.1:0",
        "--log.level", "debug", "--log.format", "json", "--log.file", $logFile
      )) { $psi.ArgumentList.Add($argument) }
    $psi.WorkingDirectory = $probeRoot
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    foreach ($key in @($psi.Environment.Keys)) {
      if ($key -match '^CONTROL_PLANE_|^TUNNEL_CLIENT_|^MCP_|^OPENAI_|^LOG_|^HEALTH_|^HARPOON_|^CLOUDFLARED_|^(?i:http_proxy|https_proxy|all_proxy|XDG_CONFIG_HOME)$') {
        [void]$psi.Environment.Remove($key)
      }
    }
    $psi.Environment["FORGEMCP_DEADLINE_PROBE_TOKEN"] = "fixture-" + [Guid]::NewGuid().ToString("N")
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $psi
    if (-not $process.Start()) { throw "Private tunnel-client did not start." }
    $started = $true
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    $responses = @{}
    while ([DateTime]::UtcNow -lt $deadline -and -not $process.HasExited) {
      foreach ($body in $plane.Responses.ToArray()) {
        $response = $body | ConvertFrom-Json -AsHashtable -Depth 30
        $responses[[string]$response.request_id] = $response
      }
      if ($responses.ContainsKey("cmd_deadline_probe_4")) { break }
      Start-Sleep -Milliseconds 50
    }
    if ($process.HasExited) { throw "Private tunnel-client exited unexpectedly with code $($process.ExitCode)." }
    if ($plane.Errors.Count -ne 0) { throw "Private control-plane error: $($plane.Errors.ToArray() -join '; ')" }
    $received = @(Get-Content -LiteralPath $trace | ForEach-Object { $_ | ConvertFrom-Json -AsHashtable -Depth 30 })
    $expectedIds = @(0, 1, 0, 2)
    $markers = @("after-timeout-0-first", "independent-id-1", "after-timeout-0-second", "independent-id-2")
    for ($index = 1; $index -le 4; $index++) {
      $key = "cmd_deadline_probe_$index"
      if (-not $responses.ContainsKey($key)) { throw "$scenario did not post response $key." }
      $response = $responses[$key]
      $rpc = $response.resp_json
      $expectFailure = $ExpectRetiredIdFailure -and ($index -eq 1 -or ($index -eq 3 -and -not $LateResponse))
      $expectedCode = if ($expectFailure) { 502 } else { 200 }
      Write-Host "$scenario request=$index callerId=$($expectedIds[$index - 1]) status=$($response.resp_code) expected=$expectedCode"
      if ($response.resp_code -ne $expectedCode -or $rpc.id -is [string] -or $rpc.id -cne $expectedIds[$index - 1]) {
        throw "${scenario}: unexpected status or response ID for $key. Continuous ID reuse must recover after a deadline."
      }
      $reached = @($received | Where-Object { $_.marker -ceq $markers[$index - 1] })
      if ($expectFailure) {
        $failure = $rpc.error.data.tunnel_failure
        if ($failure.source -cne "client_internal" -or $failure.transport_error_kind -cne "unknown" -or $failure.upstream_response_received -ne $false -or $reached.Count -ne 0) {
          throw "The expected retired-ID failure was not reproduced before stdio forwarding."
        }
      } elseif ($rpc.result.content[0].text -cne $markers[$index - 1] -or $reached.Count -ne 1) {
        throw "Response correlation or exactly-once forwarding failed for $key."
      }
    }
    if (@($received | Where-Object { $_.marker -ceq "original" }).Count -ne 1) { throw "The original timed-out request did not reach the stub exactly once." }
    # The Windows client holds its log file exclusively. Read it after stopping
    # this private instance; liveness was checked before any assertions above.
    $process.Kill($true)
    $process.WaitForExit()
    $started = $false
    $clientLogs = [IO.File]::ReadAllText($logFile)
    if (-not $clientLogs.Contains("command response deadline reached", [StringComparison]::Ordinal)) {
      throw "The poll-envelope response deadline was not exercised."
    }
    Write-Host "PASS: $scenario; private client remained alive; replies matched their own requests."
  } finally {
    if ($null -ne $process) {
      try {
        if ($started -and -not $process.HasExited) { $process.Kill($true); $process.WaitForExit() }
        foreach ($task in @($stdoutTask, $stderrTask)) {
          if ($null -ne $task) { [void]$task.GetAwaiter().GetResult() }
        }
      } finally { $process.Dispose() }
    }
    if ($null -ne $plane) { $plane.Dispose() }
    $resolved = [IO.Path]::GetFullPath($probeRoot).TrimEnd('\')
    if ([IO.Path]::GetDirectoryName($resolved) -cne $workspace -or [IO.Path]::GetFileName($resolved) -notmatch '^\.tmp-tunnel-deadline-probe-[a-f0-9]{32}$') {
      throw "Unexpected private probe cleanup target: $resolved"
    }
    if (Test-Path -LiteralPath $resolved -PathType Container) {
      $items = @(Get-Item -LiteralPath $resolved -Force) + @(Get-ChildItem -LiteralPath $resolved -Recurse -Force)
      if (@($items | Where-Object { ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 }).Count -ne 0) {
        throw "Private probe cleanup refused a reparse point."
      }
      Remove-Item -LiteralPath $resolved -Recurse -Force
    }
  }
}

& $client --version
if ($LASTEXITCODE -ne 0) { throw "Could not read the tunnel-client version." }
Invoke-DeadlineScenario $false
Invoke-DeadlineScenario $true
if ($ExpectRetiredIdFailure) {
  Write-Host "PASS: reproduced the retired-ID compatibility failure. This is not a repaired-client acceptance result."
} else {
  Write-Host "PASS: response deadline recovery with reused IDs and late replies."
}

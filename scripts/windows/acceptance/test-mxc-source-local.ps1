#Requires -Version 7.0
# A private release snapshot and synthetic projects only. No deployment,
# elevation, product state, ACL updates, external network or Tunnel connection.
[CmdletBinding()]
param([switch]$DoctorOnly, [switch]$WithRust, [switch]$RepositoryCheck, [switch]$Benchmark, [switch]$PanelScratch, [switch]$ProjectBindings, [switch]$MultiEnvironment, [switch]$CustomScriptModes,
      [string]$ViteFixture, [string]$GoSdk, [string]$RustFixture, [string]$PythonFixture,
      [string]$GradleDistribution, [string]$JbrSdk, [string]$AndroidSdk, [string]$AndroidMaven)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This acceptance test requires Windows.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal, non-elevated session.'
}
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..\target\release')).Path
$repositoryRoot = Split-Path -Parent (Split-Path -Parent $source)
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-v4-accept-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $name
$bin = Join-Path $lab 'runtime'
# Exercise PowerShell 5.1 startup and a 260+ character private Git path even
# with a short TEMP. The project, scratch and loose tree object add 130 chars.
$data = (Join-Path $lab 'registry').PadRight(130, 'x')
# AGP rejects non-ASCII project roots on Windows.
$repo = Join-Path $lab $(if ($AndroidSdk) { 'sample app' } else { '项目 A' })
$other = Join-Path $lab 'project B'
$fixtureGitConfig = Join-Path $lab 'host.gitconfig'
$controller = Join-Path $bin 'forgemcp.exe'
$script:Core = $null
$script:RequestId = 0
$script:ProtocolVersion = '2026-07-28'
$utf8 = [Text.UTF8Encoding]::new($false)

function Invoke-ProjectCommand([string[]]$Arguments) {
  $result = & $controller --data-root $data project @Arguments
  if ($LASTEXITCODE -ne 0) { throw "Project command failed ($Arguments)" }
  return $result
}

function Invoke-FixtureGit([string[]]$Arguments) {
  $output = & git -C $repo @Arguments
  if ($LASTEXITCODE -ne 0) { throw "Fixture Git failed ($Arguments)" }
  return $output
}

function Assert-Acceptance([bool]$Condition, [string]$Label) {
  if (-not $Condition) { throw "Failed check $Label" }
}

function New-McpParams([Collections.IDictionary]$Values) {
  $copy = [ordered]@{}
  foreach ($key in $Values.Keys) { $copy[[string]$key] = $Values[$key] }
  $copy["_meta"] = [ordered]@{
    "io.modelcontextprotocol/protocolVersion" = $script:ProtocolVersion
    "io.modelcontextprotocol/clientCapabilities" = @{}
    "io.modelcontextprotocol/clientInfo" = [ordered]@{
      name = "forgemcp-mxc-acceptance"
      version = "1.0.0"
    }
  }
  return $copy
}

function New-McpEnvelope(
  [object]$Id,
  [string]$Method,
  [Collections.IDictionary]$Params
) {
  return [ordered]@{
    jsonrpc = "2.0"
    id = $Id
    method = $Method
    params = New-McpParams $Params
  }
}

function Send-McpEnvelope([Collections.IDictionary]$Envelope) {
  $line = $Envelope | ConvertTo-Json -Depth 40 -Compress
  $script:Core.StandardInput.WriteLine($line)
  $script:Core.StandardInput.Flush()
  $responseLine = $script:Core.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(65)).GetAwaiter().GetResult()
  if ([string]::IsNullOrWhiteSpace($responseLine)) {
    throw "ForgeMCP MXC Core returned no MCP response."
  }
  $response = $responseLine | ConvertFrom-Json -Depth 80 -AsHashtable
  Assert-Acceptance ($response.id -eq $Envelope.id) 'JSON-RPC correlation'
  return $response
}

function Send-McpRequest([string]$Method, [Collections.IDictionary]$Params) {
  $script:RequestId++
  return Send-McpEnvelope (New-McpEnvelope $script:RequestId $Method $Params)
}

function Call-ToolRaw(
  [string]$Name,
  [Collections.IDictionary]$Arguments
) {
  return Send-McpRequest "tools/call" ([ordered]@{
      name = $Name
      arguments = $Arguments
    })
}

function Invoke-AcceptanceTool([string]$Tool, [hashtable]$Parameters = @{}, [string]$Alias = 'alpha') {
  if ($Alias) { $Parameters.project = $Alias }
  $reply = Call-ToolRaw $Tool $Parameters
  if ($reply.Contains('error') -or $reply.result['isError']) {
    throw "$Tool failed $($reply | ConvertTo-Json -Depth 12 -Compress)"
  }
  return $reply.result.structuredContent
}

function Invoke-AcceptanceShell([string]$Command, [switch]$Write, [string]$Cwd = '.', [int]$Timeout = 20, [string]$Alias = 'alpha') {
  $tool = if ($Write) { 'execute_project_shell_write' } else { 'execute_project_shell' }
  $value = Invoke-AcceptanceTool $tool @{ command=$Command; cwd=$Cwd; timeoutSeconds=$Timeout } $Alias
  if ($value.Contains('taskId')) {
    $deadline = [DateTime]::UtcNow.AddSeconds($Timeout + 10)
    while ($value.status -in 'queued','running' -and [DateTime]::UtcNow -lt $deadline) {
      Start-Sleep -Seconds 1
      $value = Invoke-AcceptanceTool 'get_project_task_status' @{taskId=$value.taskId} $Alias
    }
    if (!$value.Contains('output')) { throw "Shell task ended without output ($($value.status))" }
    $value = $value.output
  }
  if (-not $value.Contains('exitCode')) { throw "No command result $($value | ConvertTo-Json -Depth 5)" }
  return $value
}

function Assert-ExitSuccess([object]$Value, [string]$Label) {
  if ($Value.exitCode -ne 0) {
    throw "$Label exited with $($Value.exitCode) | $($Value.stderr) | $($Value.stdout)"
  }
}

function Stop-AcceptanceCore {
  if ($null -eq $script:Core) { return }
  try {
    $script:Core.StandardInput.Close()
    if (-not $script:Core.WaitForExit(10000)) {
      $script:Core.Kill($true)
      $script:Core.WaitForExit()
      throw "MCP server failed to shut down on EOF."
    }
    $errors = $script:Stderr.GetAwaiter().GetResult()
    if ($script:Core.ExitCode -ne 0 -and $errors) { Write-Host $errors }
    Assert-Acceptance ($script:Core.ExitCode -eq 0) 'Core closed cleanly'
  } finally {
    $script:Core.Dispose()
    $script:Core = $null
  }
}

# Prove the host fixture is reachable before checking MXC's loopback rule.
# Never contact a third-party address or a pre-existing service.
function Test-LoopbackBoundary {
  $loopback = [Net.IPAddress]::Loopback
  $listener = [Net.Sockets.TcpListener]::new($loopback,0)
  try {
    $listener.Start()
    $port = $listener.LocalEndpoint.Port
    $control = [Net.Sockets.TcpClient]::new()
    try {
      $control.Connect($loopback,$port)
      $listener.AcceptTcpClient().Dispose()
    } finally { $control.Dispose() }

    $command = @'
$ErrorActionPreference = 'Stop'
$client = [Net.Sockets.TcpClient]::new()
try {
  $connecting = $client.ConnectAsync([Net.IPAddress]::Loopback, PORT_NUMBER)
  if ($connecting.Wait(3000)) { throw 'Unexpected access to the host listener' }
  Write-Output 'blocked by timeout'
} catch {
  $cause = $_.Exception.GetBaseException()
  if ($cause -isnot [Net.Sockets.SocketException]) { throw }
  Write-Output ('blocked by ' + $cause.SocketErrorCode)
} finally { $client.Dispose() }
'@
    $probe = Invoke-AcceptanceShell -Command $command.Replace('PORT_NUMBER', $port.ToString())
    Assert-ExitSuccess $probe 'loopback probe'
    Assert-Acceptance ($probe.stdout.StartsWith('blocked by ') -and -not $listener.Pending()) 'isolated loopback'
    Write-Host "PASS host loopback reachable, isolated Shell $($probe.stdout.Trim())"
  } finally { $listener.Stop() }
}

function Test-VerboseProbe($Report) {
  $tool = $Report.tools[0]
  if ($tool.name -eq 'short-lines.exe') {
    Assert-Acceptance ($tool.status -eq 'passed' -and $tool.outputTruncated -and
      $tool.output -ceq ((1..8) -join "`n")) "eight whole lines under PowerShell $($Report.shellVersion)"
    return
  }
  Assert-Acceptance ($tool.status -eq 'nonzero' -and $tool.exitCode -eq 7 -and
    $tool.outputTruncated -and $tool.output.Length -le 320 -and $tool.output.Contains("`n") -and
    $tool.output.Split("`n").Count -le 8) "bounded multiline probe preserves exit code under PowerShell $($Report.shellVersion), actual status $($tool.status)"
}

function Test-InboxShell([string]$Alias = 'alpha', [bool]$Expected = $true, [string]$ProbePath = '', [switch]$Inventory) {
  # Simulate a machine without PowerShell 7 in the helper's application roots.
  # The host and the rest of the test keep their actual environment.
  $info = [Diagnostics.ProcessStartInfo]::new($controller)
  $action = if ($ProbePath) { 'probe',[IO.Path]::GetFileName($ProbePath),$ProbePath } elseif ($Inventory) { 'check' } else { 'check','forge-system-test.exe' }
  foreach ($arg in @('--data-root',$data,'project','tools',$Alias) + $action) {
    $info.ArgumentList.Add($arg)
  }
  $info.UseShellExecute = $false
  $info.WorkingDirectory = $bin
  $info.CreateNoWindow = $true
  $info.RedirectStandardOutput = $true
  $info.RedirectStandardError = $true
  $info.StandardOutputEncoding = $utf8
  $info.StandardErrorEncoding = $utf8
  foreach ($key in @('ProgramFiles','ProgramW6432','ProgramFiles(x86)')) {
    $info.Environment[$key] = Join-Path $lab 'empty-programs'
  }
  $process = [Diagnostics.Process]::Start($info)
  try {
    $report = $process.StandardOutput.ReadToEndAsync()
    $problem = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit(45000)) {
      $process.Kill($true)
      throw 'Windows PowerShell tool check timed out.'
    }
    if ($process.ExitCode -ne 0) { throw "Windows PowerShell check failed $($problem.GetAwaiter().GetResult())" }
    $result = $report.GetAwaiter().GetResult() | ConvertFrom-Json
    Assert-Acceptance ($result.shellVersion -like '5.1.*' -and $result.tools.Count -gt 0) 'inbox PowerShell 5.1'
    if ($ProbePath) { Test-VerboseProbe $result; return }
    $fixture = @($result.tools | Where-Object name -eq 'forge-system-test.exe')
    Assert-Acceptance ($fixture.Count -eq 1) 'inbox lookup and dynamic discovery find the same file'
    $found = $fixture[0].path -eq (Join-Path $lab 'empty-programs\Git\cmd\forge-system-test.exe')
    Assert-Acceptance ($found -eq $Expected) "per-project installed tool exclusion for $Alias"
    $systemRoot = Join-Path $lab 'empty-programs\Git'
    $reported = @($result.directories | Where-Object { $_.root -eq $systemRoot -and $_.source -eq 'system' })
    $access = if ($Expected) { 'system' } else { 'blocked' }
    Assert-Acceptance (($reported.Count -eq 1) -eq $Expected -and $fixture[0].host[0].access -eq $access -and
      $fixture[0].host[0].source -eq 'system' -and !$fixture[0].windows) 'system fallback and effective exclusion are visible to the panel'
  } finally { $process.Dispose() }
}

# Report measurements without fragile absolute timing thresholds. The cold
# sample includes gateway project initialization and its first MXC validation.
function Measure-IsolatedCommands {
  $commands = [ordered]@{
    cold = 'Write-Output ok'
    repeat = 'Write-Output ok'
    path = '(Get-Command git.exe -CommandType Application).Name'
    large = 'Write-Output ok'
  }
  foreach ($label in $commands.Keys) {
    if ($label -eq 'large') {
      foreach ($dir in 1..100) {
        $folder = [IO.Directory]::CreateDirectory((Join-Path $repo "target\bench\p$dir"))
        foreach ($n in 1..100) { [IO.File]::WriteAllText((Join-Path $folder.FullName "$n.txt"),'x') }
      }
    }
    $runs = if ($label -eq 'cold') { 1 } else { 5 }
    $samples = @(foreach ($n in 1..$runs) {
      $watch = [Diagnostics.Stopwatch]::StartNew()
      $value = Invoke-AcceptanceShell $commands[$label]
      $watch.Stop()
      Assert-ExitSuccess $value $label
      Assert-Acceptance ($value.stdout.Trim() -eq $(if ($label -eq 'path') {'git.exe'} else {'ok'})) $label
      $watch.ElapsedMilliseconds
    })
    $median = ($samples | Sort-Object)[[int][Math]::Floor($runs/2)]
    Write-Host "MXC $label median=$median ms samples=$($samples -join ',')"
  }
  $copy = Invoke-AcceptanceShell -Write -Command @'
$ErrorActionPreference = 'Stop'
[IO.File]::WriteAllBytes('input.bin',[byte[]]::new(4MB))
$watch = [Diagnostics.Stopwatch]::StartNew()
foreach ($n in 1..8) { [IO.File]::Copy('input.bin',"copy$n.bin") }
$watch.Stop()
Write-Output "32MiB copy=$($watch.ElapsedMilliseconds) ms"
try {
  $watch.Restart()
  foreach ($n in 1..8) { $null = New-Item -ItemType HardLink -Path "link$n.bin" -Target .\input.bin }
  Write-Output "8 hard links=$($watch.ElapsedMilliseconds) ms"
} catch { Write-Output 'hard links unavailable, copy required' }
'@
  Assert-ExitSuccess $copy 'copy benchmark'
  Write-Host $copy.stdout.Trim()
  if ($WithRust) {
    foreach ($label in 'initial','incremental') {
      $watch = [Diagnostics.Stopwatch]::StartNew()
      $build = Invoke-AcceptanceShell -Write -Command 'cargo build --offline --quiet' -Timeout 90
      Assert-ExitSuccess $build "benchmark cargo $label"
      Write-Host "MXC cargo $label $($watch.ElapsedMilliseconds) ms"
    }
  }
}

function Test-ProjectToolGrants {
  $toolsRoot = Join-Path $lab '临时 工具'
  $folder = Join-Path $toolsRoot 'bin'
  $another = Join-Path $lab '项目 A dev'
  [void](New-Item -ItemType Directory -Path $folder,$another)
  $app = Join-Path $folder 'forge-fixture.exe'
  $broken = Join-Path $folder 'broken-fixture.exe'
  Copy-Item -LiteralPath $controller -Destination $app
  [IO.File]::WriteAllText($broken,'not executable')
  $null = Invoke-ProjectCommand @('add',$another,'--alias','alpha-dev','--enable-shell')
  # The helper has a fixed Git\cmd search location even when Windows PATH
  # lacks it. Use synthetic Program Files only in the child process.
  $installation = Join-Path $lab 'empty-programs\Git'
  $systemBin = Join-Path $installation 'cmd'
  [void][IO.Directory]::CreateDirectory($systemBin)
  Copy-Item -LiteralPath $controller -Destination (Join-Path $systemBin 'forge-system-test.exe')
  Test-InboxShell
  $null = Invoke-ProjectCommand @('tools','alpha','block',$installation)
  Test-InboxShell 'alpha' $false
  Test-InboxShell 'alpha' $false -Inventory
  Test-InboxShell 'alpha-dev' $true -Inventory
  $null = Invoke-ProjectCommand @('tools','alpha','restore',$installation)
  Test-InboxShell
  Write-Host 'PASS real Windows PowerShell 5.1 and automatic system tool block, isolation and restore under MXC'
  $id = ((Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json) | Where-Object alias -eq 'alpha').projectId
  $check = {
    param($Alias,$Expected)
    $result = Invoke-ProjectCommand @('tools',$Alias,'check','forge-fixture.exe') | ConvertFrom-Json
    Assert-Acceptance (($result.tools[0].path -eq $app) -eq $Expected) "tool scope $Alias expected $Expected"
  }
  & $check 'alpha' $false
  & $check 'alpha-dev' $false
  $null = & $controller --data-root $data project tools alpha-dev add $toolsRoot --project-id $id 2>&1
  Assert-Acceptance ($LASTEXITCODE -ne 0) 'stale confirmation rejected'
  $linked = Join-Path $lab 'link-to-tools'
  $null = New-Item -ItemType Junction -Path $linked -Target $toolsRoot
  try {
    $null = & $controller --data-root $data project tools alpha add $linked 2>&1
    Assert-Acceptance ($LASTEXITCODE -ne 0) 'linked tool directory rejected'
    $null = & $controller --data-root $data project tools alpha add (Join-Path $linked 'bin') 2>&1
    Assert-Acceptance ($LASTEXITCODE -ne 0) 'tool directory with linked ancestor rejected'
  } finally { [IO.Directory]::Delete($linked) }
  $null = Invoke-ProjectCommand @('tools','alpha','add',$toolsRoot,'--project-id',$id)
  & $check 'alpha' $true
  & $check 'alpha-dev' $false
  $nested = Join-Path $folder 'nested'
  [void][IO.Directory]::CreateDirectory($nested)
  $marker = Join-Path $repo 'must-not-run.txt'
  $fixtureName = '设计工具_v4.5_win64.cmd'
  $batch = Join-Path $folder 'forge-batch-fixture.bat'
  $legacy = Join-Path $folder 'forge-legacy-fixture.com'
  [IO.File]::WriteAllText($batch,'@echo ran > must-not-run.txt')
  [IO.File]::WriteAllBytes($legacy,[byte[]]@())
  foreach ($p in @((Join-Path $folder $fixtureName),(Join-Path $toolsRoot $fixtureName),(Join-Path $nested 'not-recursive.cmd'))) {
    [IO.File]::WriteAllText($p,'@echo ran > must-not-run.txt')
  }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  $inventory = Invoke-ProjectCommand @('tools','alpha','check') | ConvertFrom-Json
  $elapsed = $clock.ElapsedMilliseconds
  $entry = @($inventory.tools | Where-Object name -eq $fixtureName)
  Assert-Acceptance ($entry.Count -eq 1 -and $entry[0].path -eq (Join-Path $toolsRoot $fixtureName) -and
    $entry[0].host.Count -eq 2 -and $entry[0].host[0].access -eq 'manual') 'dynamic resolution and duplicate locations'
  Assert-Acceptance (!(Test-Path -LiteralPath $marker) -and
    !($inventory.tools | Where-Object name -eq 'not-recursive.cmd')) 'inventory does not execute candidates or recurse'
  foreach ($expectedPath in @($app,$batch,$legacy)) {
    $hit = @($inventory.tools | Where-Object path -eq $expectedPath)
    Assert-Acceptance ($hit.Count -eq 1 -and $hit[0].host[0].path -eq $expectedPath) 'dynamic EXE, BAT and COM locations'
  }
  Assert-Acceptance (@($inventory.tools | Where-Object { $_.name -eq 'cmd.exe' -and $_.path -and $_.windows }).Count -eq 1) 'Windows built-in classification'
  $second = Invoke-ProjectCommand @('tools','alpha-dev','check') | ConvertFrom-Json
  Assert-Acceptance (!($second.tools | Where-Object name -eq $fixtureName)) 'dynamic inventory is project specific'
  Write-Host "PASS real MXC dynamic discovery, duplicate ordering, built-ins, project scope and non-execution in $elapsed ms"
  $ok = Invoke-ProjectCommand @('tools','alpha','probe','forge-fixture.exe',$app) | ConvertFrom-Json
  Assert-Acceptance ($ok.tools[0].status -eq 'passed' -and !$ok.tools[0].outputTruncated -and
    $ok.tools[0].output -like 'ForgeMCP 4.*') 'short version probe is complete'
  # The displayed excerpt must never terminate the child before its actual
  # exit code is known. The fixture runs only via a path-bound MXC probe.
  $verboseExe = Join-Path $folder 'verbose-fixture.exe'
  $sourceFile = Join-Path $lab 'verbose.cs'
  [IO.File]::WriteAllText($sourceFile,@'
using System;
class Verbose {
  static int Main(string[] args) {
    if (args.Length != 1 || args[0] != "--version") return 4;
    if (AppDomain.CurrentDomain.FriendlyName == "short-lines.exe") {
      for (int i = 1; i <= 9; ++i) Console.WriteLine(i);
      return 0;
    }
    Console.Error.WriteLine("diagnostic");
    for (int i = 0; i < 300; ++i) Console.WriteLine(new string('x', 80));
    System.Threading.Thread.Sleep(200);
    return 7;
  }
}
'@,$utf8)
  & (Join-Path $env:windir 'Microsoft.NET\Framework64\v4.0.30319\csc.exe') /nologo /target:exe "/out:$verboseExe" $sourceFile
  Assert-Acceptance ($LASTEXITCODE -eq 0) 'verbose tool fixture compiled'
  Test-VerboseProbe (Invoke-ProjectCommand @('tools','alpha','probe','verbose-fixture.exe',$verboseExe) | ConvertFrom-Json)
  Test-InboxShell -ProbePath $verboseExe
  $linesExe = Join-Path $folder 'short-lines.exe'
  Copy-Item -LiteralPath $verboseExe -Destination $linesExe
  Test-VerboseProbe (Invoke-ProjectCommand @('tools','alpha','probe','short-lines.exe',$linesExe) | ConvertFrom-Json)
  Test-InboxShell -ProbePath $linesExe
  Write-Host 'PASS bounded version output, stderr and actual nonzero exit code in default and inbox PowerShell'
  $different = Invoke-ProjectCommand @('tools','alpha','probe','forge-fixture.exe',(Join-Path $toolsRoot 'forge-fixture.exe')) | ConvertFrom-Json
  Assert-Acceptance ($different.tools[0].status -eq 'changed') 'changed resolution never launched'
  $invalid = Invoke-ProjectCommand @('tools','alpha','probe','broken-fixture.exe',$broken) | ConvertFrom-Json
  Assert-Acceptance ($invalid.tools[0].status -in 'start-failed','nonzero') 'discovery is distinct from startup'
  $v2 = Join-Path $lab '升级后的工具'
  [void][IO.Directory]::CreateDirectory($v2)
  $replacement = Join-Path $v2 'forge-fixture.exe'
  Copy-Item -LiteralPath $controller -Destination $replacement
  [IO.File]::Delete($app)
  try {
    $gone = Invoke-ProjectCommand @('tools','alpha','check','forge-fixture.exe') | ConvertFrom-Json
    Assert-Acceptance (!$gone.tools[0].path) 'a changed installation path does not inherit the manual grant'
    $probeGone = Invoke-ProjectCommand @('tools','alpha','probe','forge-fixture.exe',$app) | ConvertFrom-Json
    Assert-Acceptance ($probeGone.tools[0].status -eq 'changed') 'stale probe fails after an upgrade'
    $null = Invoke-ProjectCommand @('tools','alpha','add',$v2)
    $moved = Invoke-ProjectCommand @('tools','alpha','check','forge-fixture.exe') | ConvertFrom-Json
    Assert-Acceptance ($moved.tools[0].path -eq $replacement) 'upgraded tool requires the new directory grant'
    $null = Invoke-ProjectCommand @('tools','alpha','remove',$v2)
  } finally { Copy-Item -LiteralPath $controller -Destination $app }
  Write-Host 'PASS junction rejection, changed installation path and explicit re-grant'
  $null = Invoke-ProjectCommand @('tools','alpha-dev','add',$toolsRoot)
  $null = Invoke-ProjectCommand @('tools','alpha','remove',$toolsRoot)
  & $check 'alpha' $false
  & $check 'alpha-dev' $true
  $null = Invoke-ProjectCommand @('tools','alpha','restore',$toolsRoot)
  & $check 'alpha' $false
  $null = Invoke-ProjectCommand @('tools','alpha-dev','remove',$toolsRoot)
  $null = Invoke-ProjectCommand @('shell','alpha-dev','disable')
  $null = Invoke-ProjectCommand @('remove','alpha-dev','--confirm')
  [IO.File]::WriteAllText((Join-Path $toolsRoot 'outside.txt'),'fixture-tool-data')
  Write-Host 'PASS two similar project names, fresh processes, path-bound probes, revocation and restoration'
}

function Start-AcceptanceCore([string]$FixturePrograms) {
  $psi = [Diagnostics.ProcessStartInfo]::new()
  $psi.FileName = $controller
  foreach ($arg in @('serve','--data-root',$data,'--max-access','sandboxed-exec','--log-level','error','--log-file','-')) {
    $psi.ArgumentList.Add($arg)
  }
  $psi.WorkingDirectory = $bin
  $psi.UseShellExecute = $false
  $psi.CreateNoWindow = $true
  $psi.RedirectStandardInput = $true
  $psi.RedirectStandardOutput = $true
  $psi.RedirectStandardError = $true
  $psi.StandardInputEncoding = $utf8
  $psi.StandardOutputEncoding = $utf8
  $psi.StandardErrorEncoding = $utf8
  $psi.Environment["FORGEMCP_PRIVATE_SENTINEL"] = 'do-not-inherit'
  $psi.Environment["GIT_CONFIG_GLOBAL"] = $fixtureGitConfig
  if ($FixturePrograms) {
    foreach ($key in @('ProgramFiles','ProgramW6432','ProgramFiles(x86)')) { $psi.Environment[$key] = $FixturePrograms }
  }
  $script:Core = [Diagnostics.Process]::Start($psi)
  $script:Stderr = $script:Core.StandardError.ReadToEndAsync()
}

function Test-PanelScratch {
  # Use the unmodified desktop test binary. In particular, do not override
  # TEMP or TMP to point at the project to make child processes start.
  $panelTest = Join-Path $repositoryRoot 'target\desktop\ForgeMCP-PanelTest.exe'
  if (!(Test-Path -LiteralPath $panelTest -PathType Leaf)) { throw 'Build with -TestOnly -TestPanel first.' }
  Copy-Item -LiteralPath $panelTest -Destination $repo
  try {
    Start-AcceptanceCore
    # Reproduce the child working-directory failure independently of WPF.
    $probe = @'
$nested = Join-Path $env:TEMP ('s' * 110)
[void][IO.Directory]::CreateDirectory($nested)
$start = [Diagnostics.ProcessStartInfo]::new("$env:SystemRoot\System32\cmd.exe", '/D /C exit 0')
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.WorkingDirectory = $nested
$child = [Diagnostics.Process]::Start($start)
$child.WaitForExit()
if ($child.ExitCode -ne 0) { exit 2 }
Write-Output "temp=$($env:TEMP.Length) cwd=$($nested.Length)"
'@
    foreach ($write in $false,$true) {
      $result = Invoke-AcceptanceShell -Write:$write -Command $probe
      Assert-ExitSuccess $result "MXC nested child process (write=$write)"
      Assert-Acceptance ($result.stdout.Trim() -match '^temp=\d+ cwd=\d+$') 'child completed'
      Write-Host "PASS MXC nested child process (write=$write) $($result.stdout.Trim())"
    }
    foreach ($mode in '--build-environments','--binding-management','--tray-only') {
      $result = Invoke-AcceptanceShell -Write -Timeout 180 -Command ".\ForgeMCP-PanelTest.exe $mode"
      Assert-ExitSuccess $result "MXC panel $mode"
      $expected = switch ($mode) {
        '--build-environments' { 'PASS P3 concrete project bindings' }
        '--binding-management' { 'PASS WPF build environment navigation' }
        '--tray-only' { 'PASS busy refusal' }
      }
      Assert-Acceptance ($result.stdout.Contains($expected)) "MXC panel $mode completed"
      Write-Host "PASS MXC panel $mode with controller-assigned scratch"
    }
  } finally { Stop-AcceptanceCore }
}

function Test-ToolEnvironment {
  $setup = Join-Path $lab 'setup.ps1'
  [IO.File]::WriteAllText($setup, '$env:TEST_PROFILE="selected"')
  $null = Invoke-ProjectCommand @('tools','alpha','env',$setup)
  [IO.File]::WriteAllText($setup, 'throw "must not run"')
  try {
    Start-AcceptanceCore
    $absent = 'if ($env:TEST_PROFILE -or $env:FORGEMCP_TOOL_HOME -or $env:FORGEMCP_TOOL_SETUP) { exit 3 }'
    Assert-ExitSuccess (Invoke-AcceptanceShell $absent) 'read shell has no setup or storage'
    $seed = Invoke-AcceptanceShell -Write -Command @'
if ($env:TEST_PROFILE -ne 'selected' -or $env:FORGEMCP_TOOL_SETUP -or $env:FORGEMCP_TOOL_ROOTS) { exit 4 }
if ($env:HOME -ne $env:TEMP -or $env:TMP -ne $env:TEMP -or $env:TMPDIR -ne $env:TEMP) { exit 8 }
if ([IO.Path]::GetDirectoryName($env:TEMP) -eq [IO.Path]::GetDirectoryName($env:FORGEMCP_TOOL_HOME)) { exit 9 }
try { [void][IO.Directory]::GetFileSystemEntries([IO.Path]::GetDirectoryName($env:TEMP)); exit 10 } catch [UnauthorizedAccessException] {}
[IO.File]::WriteAllText((Join-Path $env:FORGEMCP_TOOL_HOME 'marker'),$env:TEMP)
Write-Output $env:TEMP
'@
    Assert-ExitSuccess $seed 'local setup snapshot'
    Assert-Acceptance ($seed.stdout.Contains('[redacted-project-root]')) 'scratch prefix redaction'
    $id = ((Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json) | Where-Object alias -eq 'alpha').projectId
    $lastScratch = [IO.File]::ReadAllText((Join-Path $data "$id\tools\marker"))
    Assert-Acceptance ($lastScratch.Length -le $data.Length + 26 -and !(Test-Path -LiteralPath $lastScratch)) 'short scratch cleaned, project tool data retained'
    $reuse = Invoke-AcceptanceShell -Write -Command @'
if ([IO.File]::ReadAllText((Join-Path $env:FORGEMCP_TOOL_HOME 'marker')) -eq $env:TEMP) { exit 5 }
try { [IO.File]::WriteAllText((Join-Path $env:FORGEMCP_TOOL_HOME '..\denied'),'x'); exit 6 } catch {}
try { [IO.File]::WriteAllText('.git\denied','x'); exit 7 } catch {}
Write-Output 'isolated'
'@
    Assert-ExitSuccess $reuse 'persistent tool data with isolated scratch, metadata and parent'
    $null = Invoke-ProjectCommand @('tools','alpha','env',$setup)
    $rejected = Invoke-AcceptanceShell -Write -Command 'Set-Content should-not-run.txt bad'
    Assert-Acceptance ($rejected.exitCode -ne 0 -and !(Test-Path -LiteralPath "$repo\should-not-run.txt")) 'failed setup stops command'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Command $absent) 'profile revoked'
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS tool environment isolation, local snapshot and revocation'
}


function Set-FixtureScript($Project, $Ids, $Mode, $Snapshot) {
  $draft=@{ids=$Ids;mode=$Mode;script=$Snapshot;bindings=@{}} | ConvertTo-Json -Depth 10 -Compress
  $previous=$OutputEncoding
  try {
    $OutputEncoding=$utf8
    $null=$draft | & $controller --data-root $data project tools $Project.alias configure --project-id $Project.projectId
    if ($LASTEXITCODE -ne 0) { throw 'Fixture script configuration save failed' }
  } finally { $OutputEncoding=$previous }
}

function Test-CustomScriptModes {
  $node=Join-Path $lab 'P5 node'
  $npm=Join-Path $lab 'P5 npm'
  $go=Join-Path $lab 'P5 go'
  foreach ($dir in $node,"$npm\_cacache","$go\bin","$go\src\runtime","$go\pkg\tool","$repo\mixed","$repo\docs") {
    [void][IO.Directory]::CreateDirectory($dir)
  }
  foreach ($file in "$node\node.exe","$node\npm.cmd","$go\bin\go.exe","$repo\mixed\package.json","$repo\mixed\go.mod") {
    [IO.File]::WriteAllText($file,'fixture')
  }
  [IO.File]::WriteAllText("$go\VERSION",'go1.26.0')
  $ids='node-npm,go'
  Set-FixtureBinding 'alpha' $ids @{
    'node-npm'=@{node=@{path=$node};npm=@{path=$npm}}
    'go'=@{goroot=@{path=$go;version='go1.26.0'};gomodcache=@{path=$null}}
  }
  $project=Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha'
  $grants=@($project.toolRoots | Sort-Object) -join '|'
  $snapshot=@'
if (Test-Path Env:FORGEMCP_STEP_*) { throw 'setup sources leaked into custom step' }
Add-Content -LiteralPath '.p5-log' -Value 'custom'
$env:P5_FIXTURE = 'custom'
if ($env:npm_config_offline -eq 'true' -and $env:GOROOT) {
    $env:P5_FIXTURE = 'both'
    if ($env:PATH.Split(';')[0] -ne (Join-Path $env:GOROOT 'bin')) { throw 'wrong stored order' }
}
'@
  $file=Join-Path $lab 'reviewed.ps1'
  [IO.File]::WriteAllText($file,$snapshot,$utf8)
  $null=Invoke-ProjectCommand @('tools','alpha','env',$file,'--project-id',$project.projectId)
  [IO.File]::WriteAllText($file,"throw 'source edits must not execute'",$utf8)
  function Read-P5 {
    Invoke-ProjectCommand @('tools','alpha','environment','--project-id',$project.projectId) | ConvertFrom-Json
  }
  function Set-P5($mode,$script) {
    Set-FixtureScript $project $ids $mode $script
  }
  $saved=Read-P5
  Assert-Acceptance ($saved.mode -eq 'append' -and $saved.script -ceq $snapshot -and $saved.ids -eq $ids) 'default append, exact snapshot'
  $listing=Invoke-ProjectCommand @('list','--json') | Out-String
  Assert-Acceptance (!$listing.Contains('P5_FIXTURE') -and !$listing.Contains('.p5-log')) 'ordinary listing does not disclose snapshot'
  Assert-Acceptance (!(Test-Path "$repo\.p5-log")) 'local import and view did not run script'
  $null=Invoke-ProjectCommand @('shell','alpha','enable')
  Assert-Acceptance (!(Test-Path "$repo\.p5-log")) 'local health check does not run script'
  $probe='if ($sources -or $step -or $env:FORGEMCP_TOOL_SETUP -or (Test-Path Env:FORGEMCP_STEP_*)) { exit 8 }; if ($env:P5_FIXTURE) { Write-Output $env:P5_FIXTURE } else { Write-Output off }; Add-Content -LiteralPath .p5-log -Value user'
  function P5-Probe($cwd,$expect,$count) {
    $path="$repo\$cwd\.p5-log"
    if (Test-Path $path) { Remove-Item -LiteralPath $path }
    $result=Invoke-AcceptanceShell -Cwd $cwd -Write -Command $probe
    Assert-ExitSuccess $result "P5 $expect at $cwd"
    Assert-Acceptance ($result.stdout.Trim() -eq $expect) "P5 $expect received"
    $records=@(Get-Content -LiteralPath $path)
    Assert-Acceptance ($records.Count -eq $count -and $records[-1] -eq 'user' -and ($count -eq 1 -or $records[0] -eq 'custom')) 'custom runs exactly once before user'
  }
  try {
    Start-AcceptanceCore
    Assert-ExitSuccess (Invoke-AcceptanceShell -Cwd mixed -Command 'if ($env:P5_FIXTURE) { exit 7 }') 'read shell excludes setup'
    $null=Invoke-AcceptanceTool 'git_status'
    Assert-Acceptance (!(Test-Path "$repo\mixed\.p5-log") -and !(Test-Path "$repo\.p5-log")) 'read and controlled Git no side effects'
    P5-Probe mixed both 2; P5-Probe docs custom 2
    Stop-AcceptanceCore
    # Exercise the full path, including a literal here-string, at the UTF-8 limit.
    $prefix = "$snapshot`n`$literal = @'`n中文 'quoted'`n'@`n#"
    $suffix = "`nif (`$literal -cne `"中文 'quoted'`") { throw 'snapshot changed' }`n`$env:P5_FIXTURE = 'boundary'"
    $exact = $prefix + ('x' * (16384 - $utf8.GetByteCount($prefix + $suffix))) + $suffix
    $all = 'android-gradle,node-npm,go,rust-cargo'
    Set-FixtureScript $project $all append $exact
    $boundary = Read-P5
    Assert-Acceptance ($boundary.ids -eq $all -and $boundary.script -ceq $exact -and $utf8.GetByteCount($boundary.script) -eq 16384) 'four profiles and full snapshot round trip'
    Start-AcceptanceCore
    P5-Probe mixed boundary 2
    P5-Probe docs boundary 2
    Stop-AcceptanceCore
    Set-P5 exclusive $snapshot
    Assert-Acceptance ((Read-P5).ids -eq $ids) 'paused ids retained'
    Start-AcceptanceCore
    P5-Probe mixed custom 2
    Stop-AcceptanceCore
    Set-P5 off $snapshot
    Assert-Acceptance ((Read-P5).script -ceq $snapshot) 'disable retains snapshot'
    Start-AcceptanceCore
    P5-Probe mixed off 1
    Assert-ExitSuccess (Invoke-AcceptanceShell -Cwd mixed -Write -Command 'if (!$env:GOROOT -or $env:npm_config_offline -ne "true") { exit 9 }') 'disabled script restores builtins'
    Stop-AcceptanceCore
    Set-P5 append $snapshot
    Start-AcceptanceCore
    P5-Probe mixed both 2
    Stop-AcceptanceCore
    $after=Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha'
    Assert-Acceptance ((@($after.toolRoots | Sort-Object) -join '|') -eq $grants) 'mode changes preserve grants'
    foreach ($invalid in 'throw "synthetic custom failure"','cmd.exe /d /c exit 7','private_marker {') {
      Set-P5 exclusive $invalid
      Start-AcceptanceCore
      $result=Invoke-AcceptanceShell -Write -Command 'Set-Content should-not-run-p5.txt bad'
      Assert-Acceptance ($result.exitCode -ne 0 -and $result.stderr -match 'ForgeMCP setup custom' -and
        $result.stderr -notmatch 'private_marker' -and !(Test-Path "$repo\should-not-run-p5.txt")) 'custom failure prevents user command'
      Stop-AcceptanceCore
    }
    Set-P5 append $snapshot
    Start-AcceptanceCore
    P5-Probe mixed both 2
    Stop-AcceptanceCore
    $null=Invoke-ProjectCommand @('tools','alpha','remove',$node)
    Start-AcceptanceCore
    Remove-Item -LiteralPath "$repo\mixed\.p5-log" -ErrorAction SilentlyContinue
    $result=Invoke-AcceptanceShell -Cwd mixed -Write -Command $probe
    Assert-Acceptance ($result.exitCode -ne 0 -and $result.stderr -match 'ForgeMCP setup node-npm' -and !(Test-Path "$repo\mixed\.p5-log")) 'builtin failure prevents custom and command'
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS P5 append and exclusive, exact local snapshot, single execution, mode restore, no read/Git/health side effects, fail closed'
}

function Test-BuildProfiles {
  # Use file markers only. No installed IDE, package manager or cache.
  $fixture = Join-Path $lab 'profile inputs'
  $programs = Join-Path $fixture 'programs'
  $android = Join-Path $programs 'Android'
  $jbr = Join-Path $android 'Android Studio\jbr'
  $jdk = Join-Path $fixture 'explicit jdk'
  $sdk = Join-Path $fixture 'sdk'
  $dist = Join-Path $fixture 'wrapper\dists'
  $store = Join-Path $dist 'gradle-9.6.1-bin\4ticwg1pgcbps2hj28r8so764'
  $cache = Join-Path $fixture 'caches'
  $node = Join-Path $fixture 'node'
  $npm = Join-Path $fixture 'npm-cache'
  $work = Join-Path $repo 'profile-check'
  foreach ($dir in @("$work\gradle\wrapper","$work\web","$jbr\bin","$jdk\bin","$sdk\platforms",
      "$sdk\build-tools\36.0.0","$store\gradle-9.6.1\bin","$cache\modules-2",$node,"$npm\_cacache")) {
    [void][IO.Directory]::CreateDirectory($dir)
  }
  foreach ($file in @("$work\gradlew.bat","$work\web\package.json","$jbr\bin\java.exe","$jbr\bin\javac.exe",
      "$jdk\bin\java.exe","$jdk\bin\javac.exe","$sdk\build-tools\36.0.0\aapt2.exe","$store\gradle-9.6.1-bin.zip.ok",
      "$store\gradle-9.6.1\bin\gradle.bat","$node\node.exe","$node\npm.cmd")) { [IO.File]::WriteAllText($file,'marker') }
  foreach ($root in @($jdk,$jbr)) { [IO.File]::WriteAllText("$root\release",'JAVA_VERSION="21"') }
  [IO.File]::WriteAllText("$work\gradle\wrapper\gradle-wrapper.properties",'distributionUrl=https://services.gradle.org/distributions/gradle-9.6.1-bin.zip')
  $grants = @($android,$sdk,$dist,$cache,$node,$npm)
  $null = Invoke-ProjectCommand (@('tools','alpha','prepare','android-gradle,node-npm') + $grants)
  try {
    Start-AcceptanceCore $programs
    $probe = 'Write-Output $env:JAVA_HOME'
    $result = Invoke-AcceptanceShell -Write -Cwd profile-check -Command $probe
    Assert-ExitSuccess $result 'Android Studio JBR through a granted parent'
    Assert-Acceptance ($result.stdout.Trim() -eq $jbr) 'nested JBR selected'
    $null = Invoke-ProjectCommand @('tools','alpha','add',$jdk)
    $result = Invoke-AcceptanceShell -Write -Cwd profile-check -Command $probe
    Assert-ExitSuccess $result 'explicit JDK and nested JBR'
    Assert-Acceptance ($result.stdout.Trim() -eq $jdk) 'explicit JDK takes precedence'
    $result = Invoke-AcceptanceShell -Write -Cwd 'profile-check/web' -Command 'if ($env:JAVA_HOME -or $env:npm_config_offline -ne "true") { exit 4 }; Write-Output $env:npm_config_cache'
    Assert-ExitSuccess $result 'independent npm initialization'
    Assert-Acceptance ($result.stdout.Trim() -eq $npm) 'correct read-only cache'
    foreach ($root in @($jdk,$android)) { $null = Invoke-ProjectCommand @('tools','alpha','remove',$root) }
    $rejected = Invoke-AcceptanceShell -Write -Cwd profile-check -Command $probe
    Assert-Acceptance ($rejected.exitCode -ne 0 -and $rejected.stderr -match 'No accessible JDK') 'revocation prevents JBR fallback'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
    foreach ($root in $grants | Where-Object { $_ -ne $android }) { $null = Invoke-ProjectCommand @('tools','alpha','remove',$root) }
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS MXC profile initialization with synthetic nested JBR, explicit JDK, revocation and offline npm markers'
}

function Set-FixtureBinding([string]$Alias, [string]$Ids, [hashtable]$Binding) {
  $id = (Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq $Alias).projectId
  $json = ConvertTo-Json -InputObject $Binding -Depth 6 -Compress
  $null = Invoke-ProjectCommand @('tools',$Alias,'bind',$Ids,$json,'--project-id',$id)
}

function Test-ProjectBindings {
  # These two marker-only JDKs prove which launch path reaches a Wrapper.
  # They do not purport to compile Java or select Gradle's daemon/toolchain.
  $fixture = Join-Path $lab 'binding inputs'
  $a = Join-Path $fixture 'JDK 17'
  $b = Join-Path $fixture "JDK 21 [local] 'copy'"
  $sdk = Join-Path $fixture 'android-sdk'
  $gradle = Join-Path $fixture 'gradle'
  $dist = Join-Path $gradle 'wrapper\dists\gradle-9.6.1-bin\4ticwg1pgcbps2hj28r8so764'
  foreach ($dir in @("$a\bin","$b\bin","$sdk\platforms","$sdk\build-tools\36.0.0","$gradle\caches\modules-2","$dist\gradle-9.6.1\bin")) {
    [void][IO.Directory]::CreateDirectory($dir)
  }
  foreach ($jdk in @($a,$b)) {
    foreach ($file in 'java.exe','javac.exe','jar.exe') { [IO.File]::WriteAllText("$jdk\bin\$file",'marker') }
  }
  [IO.File]::WriteAllText("$a\release",'JAVA_VERSION="17.0.1"')
  [IO.File]::WriteAllText("$b\release",'JAVA_VERSION="21.0.1"')
  foreach ($file in @("$sdk\build-tools\36.0.0\aapt2.exe","$dist\gradle-9.6.1-bin.zip.ok","$dist\gradle-9.6.1\bin\gradle.bat")) {
    [IO.File]::WriteAllText($file,'marker')
  }
  $dirs = @{ 'binding-a'=(Join-Path $lab 'app-a'); 'binding-b'=(Join-Path $lab 'app-b') }
  foreach ($name in $dirs.Keys) {
    $work = $dirs[$name]
    [void][IO.Directory]::CreateDirectory("$work\gradle\wrapper")
    [IO.File]::WriteAllText("$work\gradlew.bat",'@echo %JAVA_HOME%')
    [IO.File]::WriteAllText("$work\gradle\wrapper\gradle-wrapper.properties",'distributionUrl=https://services.gradle.org/distributions/gradle-9.6.1-bin.zip')
    $null = Invoke-ProjectCommand @('add',$work,'--alias',$name,'--enable-shell')
    foreach ($jdk in @($a,$b)) { $null = Invoke-ProjectCommand @('tools',$name,'add',$jdk) }
  }
  # A pre-binding project may grant more than one JDK. Opening the
  # configuration must not pick one or rewrite the unbound registration.
  $null = Invoke-ProjectCommand @('tools','binding-a','prepare','android-gradle',$sdk,"$gradle\caches","$gradle\wrapper\dists")
  $registryFile=Join-Path $data 'registry.json'
  $before=(Get-FileHash -LiteralPath $registryFile).Hash
  $legacy=Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'binding-a'
  $draft=Invoke-ProjectCommand @('tools','binding-a','environment','--project-id',$legacy.projectId) | ConvertFrom-Json
  $bindings=Invoke-ProjectCommand @('tools','binding-a','bindings','--project-id',$legacy.projectId) | ConvertFrom-Json -AsHashtable
  Assert-Acceptance ($draft.ids -eq 'android-gradle' -and $bindings.Count -eq 0 -and
    (Get-FileHash -LiteralPath $registryFile).Hash -eq $before) 'legacy management reads preserve registry bytes'
  try {
    Start-AcceptanceCore
    $rejected=Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Set-Content ambiguous.txt bad'} 'binding-a'
    Assert-Acceptance ($rejected.exitCode -ne 0 -and $rejected.stderr -match 'Multiple JDKs found' -and
      !(Test-Path -LiteralPath "$($dirs['binding-a'])\ambiguous.txt")) 'ambiguous legacy JDK blocks the command'
  } finally { Stop-AcceptanceCore }
  $picks = @{
    jdk=@{path=$a;version='17.0.1'}; sdk=@{path=$sdk}; gradle=@{path=$gradle}
  }
  Set-FixtureBinding 'binding-a' 'android-gradle' @{'android-gradle'=$picks}
  $bound=Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'binding-a'
  Assert-Acceptance ($bound.projectId -eq $legacy.projectId -and
    !(Compare-Object $bound.toolRoots $legacy.toolRoots)) 'explicit JDK selection preserves all existing grants'
  Write-Host 'PASS legacy reads, ambiguous JDK refusal and explicit selection with unchanged grants'
  $picks.jdk = @{path=$b;version='21.0.1'}
  Set-FixtureBinding 'binding-b' 'android-gradle' @{'android-gradle'=$picks}
  $probe = @{command='.\gradlew.bat'}
  try {
    foreach ($round in 1..2) {
      Start-AcceptanceCore
      foreach ($name in $dirs.Keys) {
        $expected = if ($name -eq 'binding-a') { $a } else { $b }
        $out = Invoke-AcceptanceTool 'execute_project_shell_write' $probe.Clone() $name
        Assert-ExitSuccess $out 'Wrapper launch path'
        Assert-Acceptance ($out.stdout.Trim() -eq $expected) 'project-specific JDK with both roots allowed'
        $public = Invoke-AcceptanceTool 'get_project_capabilities' @{} $name | ConvertTo-Json -Depth 8
        Assert-Acceptance ($public -notmatch 'environmentBindings|binding inputs') 'no selected tools in MCP metadata'
      }
      if ($round -eq 1) { Stop-AcceptanceCore }
    }
    $null = Invoke-ProjectCommand @('tools','binding-b','remove',$b)
    $denied = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Set-Content ran bad'} 'binding-b'
    Assert-Acceptance ($denied.exitCode -ne 0 -and ![IO.File]::Exists("$($dirs['binding-b'])\ran")) 'no fallback to authorized JDK'
    $null = Invoke-ProjectCommand @('tools','binding-b','restore',$b)
    $null = Invoke-ProjectCommand @('tools','binding-b','add',$b)
    $out = Invoke-AcceptanceTool 'execute_project_shell_write' $probe.Clone() 'binding-b'
    Assert-ExitSuccess $out 'restored authorization'
    Assert-Acceptance ($out.stdout.Trim() -eq $b) 'original JDK restored'
    [IO.File]::WriteAllText("$b\release",'JAVA_VERSION="21.0.2"')
    $denied = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Set-Content ran bad'} 'binding-b'
    Assert-Acceptance ($denied.exitCode -ne 0 -and ![IO.File]::Exists("$($dirs['binding-b'])\ran")) 'in-place version change must be confirmed'
    $picks.jdk.version = '21.0.2'
    Set-FixtureBinding 'binding-b' 'android-gradle' @{'android-gradle'=$picks}
    Assert-ExitSuccess (Invoke-AcceptanceTool 'execute_project_shell_write' $probe.Clone() 'binding-b') 'confirmed replacement version'
    # Simulate a JVM notice from javac and a failing jar process. The real
    # MXC bootstrap must preserve stderr, add the hint and skip user code.
    $stub = Join-Path $fixture 'ResolverFixture.cs'
    [IO.File]::WriteAllText($stub,@'
using System;
class ResolverFixture {
  static int Main(string[] args) {
    if (args.Length == 0) return 2;
    if (args[0] == "-proc:none") {
      Console.Error.WriteLine("Picked up JAVA_TOOL_OPTIONS");
      return args.Length == 11 && args[5] == "-Xlint:-options" && System.IO.File.Exists(args[10]) ? 0 : 2;
    }
    if (args[0] != "--create" || args.Length != 8 || !System.IO.File.Exists(args[4])) return 2;
    if (System.IO.File.ReadAllText(System.IO.Path.Combine(Environment.GetEnvironmentVariable("JAVA_HOME"),"release")).Contains("25.0.5.1"))
      return 0;
    Console.Error.WriteLine("java.lang.InternalError: Error loading java.security file");
    Console.Error.WriteLine(@"Caused by: java.nio.file.AccessDeniedException: conf\security\java.security");
    Console.Error.WriteLine("at java.base/sun.nio.fs.WindowsPath.toRealPath(Unknown Source)");
    return 1;
  }
}
'@)
    & "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:exe "/out:$b\bin\javac.exe" $stub
    Assert-Acceptance ($LASTEXITCODE -eq 0) 'compile synthetic JVM fixture'
    Copy-Item -LiteralPath "$b\bin\javac.exe" -Destination "$b\bin\jar.exe" -Force
    [IO.File]::WriteAllLines("$b\release",[string[]]@('JAVA_VERSION="25.0.4.1"','IMPLEMENTOR="JetBrains s.r.o."'))
    $picks.jdk.version = '25.0.4.1'
    Set-FixtureBinding 'binding-b' 'android-gradle' @{'android-gradle'=$picks}
    $denied = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Set-Content ran bad'} 'binding-b'
    Assert-Acceptance ($denied.exitCode -ne 0 -and $denied.stderr.Contains('WindowsPath.toRealPath') -and
        $denied.stderr.Contains('Could not package the Java path resolver.') -and $denied.stderr.Contains('JDK-8352728') -and
        $denied.stderr.Contains('25.0.5.1') -and ![IO.File]::Exists("$($dirs['binding-b'])\ran")) 'JDK-8352728 setup hint and blocked command'
    [IO.File]::WriteAllLines("$b\release",[string[]]@('JAVA_VERSION="25.0.5.1"','IMPLEMENTOR="JetBrains s.r.o."'))
    $picks.jdk.version = '25.0.5.1'
    Set-FixtureBinding 'binding-b' 'android-gradle' @{'android-gradle'=$picks}
    $recovered = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='if (Get-Command Invoke-ForgeResolverTool -ErrorAction SilentlyContinue) { throw "Helper leaked" }; .\gradlew.bat'} 'binding-b'
    Assert-ExitSuccess $recovered 'synthetic JBR after version reconfirmation'
    Assert-Acceptance ($recovered.stdout.Trim() -eq $b -and !$recovered.stderr.Contains('JDK-8352728')) 'JBR recovery without warning'
    Write-Host 'PASS synthetic JDK-8352728 failure under MXC, original diagnostics, upgrade hint and recovery'
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS two project-pinned JDKs, restart, revocation, recovery and in-place replacement'
  Test-PythonBindings
}

function Test-PythonBindings {
  # The PE stubs return 91 inside MXC. Neither can initialize a venv.
  $first = Join-Path $lab 'Python A'
  $second = Join-Path $lab "Python B [local] 'copy'"
  $wheels = Join-Path $lab 'dedicated wheels'
  [void][IO.Directory]::CreateDirectory($wheels)
  foreach ($path in $first,$second) {
    foreach ($marker in 'os.py','encodings\__init__.py','venv\__init__.py','ensurepip\__init__.py') {
      $file = "$path\Lib\$marker"
      [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($file))
      [IO.File]::WriteAllText($file,'marker')
    }
    $version = if ($path -eq $first) { '3.12.1' } else { '3.13.2' }
    $stub = Join-Path $lab 'PythonMarker.cs'
    [IO.File]::WriteAllText($stub,('[assembly:System.Reflection.AssemblyInformationalVersion("' + $version + '")] class Marker { static int Main(){return 91;} }'))
    & "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:exe /platform:x64 "/out:$path\python.exe" $stub
    Assert-Acceptance ($LASTEXITCODE -eq 0) 'compile synthetic Python PE metadata'
  }
  foreach ($alias in 'alpha','beta') {
    $root = if ($alias -eq 'alpha') { $repo } else { $other }
    [IO.File]::WriteAllText("$root\pyproject.toml","python = 'untrusted.exe'")
    if ($alias -eq 'beta') { $null = Invoke-ProjectCommand @('shell',$alias,'enable') }
    foreach ($path in $first,$second,$wheels) { $null = Invoke-ProjectCommand @('tools',$alias,'add',$path) }
    $selected = if ($alias -eq 'alpha') { $first } else { $second }
    $source = if ($alias -eq 'alpha') { $wheels } else { $null }
    Set-FixtureBinding $alias 'python-pip' @{'python-pip'=@{python=@{path=$selected};wheels=@{path=$source}}}
    $info = Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq $alias
    $saved = Invoke-ProjectCommand @('tools',$alias,'bindings','--project-id',$info.projectId) | ConvertFrom-Json
    $expected = if ($alias -eq 'alpha') { '3.12.1' } else { '3.13.2' }
    Assert-Acceptance ($info.toolRoots.Count -eq 3 -and $saved.'python-pip'.python.path -eq $selected -and
      $saved.'python-pip'.python.version -ceq $expected -and $saved.'python-pip'.wheels.path -eq $source) 'static Python version and per-project binding'
  }
  function Assert-PythonBinding($alias,$message) {
    $result = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Set-Content ran-python.txt bad'} $alias
    Assert-Acceptance ($result.exitCode -ne 0 -and $result.stderr.Contains($message) -and
      ![IO.File]::Exists("$repo\ran-python.txt") -and ![IO.File]::Exists("$other\ran-python.txt")) "Python binding $alias, expected $message, got $($result.stderr)"
  }
  try {
    Start-AcceptanceCore
    Assert-ExitSuccess (Invoke-AcceptanceShell 'Write-Output read') 'read-only shell ignores Python'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd '子目录' -Command 'Write-Output unmatched') 'Python only checks starting directory'
    Assert-PythonBinding alpha 'exit 91'
    Assert-PythonBinding beta 'exit 91'
    foreach ($path in $wheels,$first) {
      $null = Invoke-ProjectCommand @('tools','alpha','remove',$path)
      Assert-PythonBinding alpha 'not authorized'
      $null = Invoke-ProjectCommand @('tools','alpha','restore',$path)
      $null = Invoke-ProjectCommand @('tools','alpha','add',$path)
      Assert-PythonBinding alpha 'exit 91'
    }
    Copy-Item -LiteralPath "$second\python.exe" -Destination "$first\python.exe" -Force
    Assert-PythonBinding alpha 'version changed'
    Assert-PythonBinding beta 'exit 91'
    Set-FixtureBinding 'alpha' 'python-pip' @{'python-pip'=@{python=@{path=$first;version='3.13.2'}}}
    Stop-AcceptanceCore
    Start-AcceptanceCore
    Assert-PythonBinding alpha 'exit 91'
    Write-Host 'PASS MXC Python binding guard, two projects, version drift, revocation and recovery. No Python execution.'
  } finally { Stop-AcceptanceCore }
}

function Copy-PythonFixture([string]$Label) {
  $sourceDir = (Resolve-Path -LiteralPath (Join-Path $PythonFixture tools)).Path
  foreach ($file in 'python.exe','Lib\venv\__init__.py','Lib\ensurepip\__init__.py') {
    Assert-Acceptance ([IO.File]::Exists("$sourceDir\$file")) "complete temporary CPython fixture: $file"
  }
  if ((Get-Item -LiteralPath $sourceDir).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
      (Get-ChildItem -LiteralPath $sourceDir -Force -Recurse -Attributes ReparsePoint)) {
    throw 'Use a self-contained CPython fixture without links.'
  }
  $copy = Join-Path $lab "Python $Label"
  Copy-Item -LiteralPath $sourceDir -Destination $copy -Recurse
  return $copy
}

function New-FixtureWheel($Directory,$Version) {
  $info = "forge_demo-$Version.dist-info"
  $entries = [ordered]@{
    'forge_demo.py' = "VERSION = '$Version'`n"
    "$info/METADATA" = "Metadata-Version: 2.1`nName: forge-demo`nVersion: $Version`n`n"
    "$info/WHEEL" = "Wheel-Version: 1.0`nGenerator: ForgeMCP-test`nRoot-Is-Purelib: true`nTag: py3-none-any`n"
  }
  $records = foreach ($entry in $entries.GetEnumerator()) {
    $bytes = $utf8.GetBytes($entry.Value)
    $hash = [Convert]::ToBase64String([Security.Cryptography.SHA256]::HashData($bytes)).TrimEnd('=').Replace('+','-').Replace('/','_')
    "$($entry.Key),sha256=$hash,$($bytes.Length)"
  }
  $entries["$info/RECORD"] = ($records + "$info/RECORD,,") -join "`n"
  $zip = [IO.Compression.ZipFile]::Open("$Directory\forge_demo-$Version-py3-none-any.whl",'Create')
  try {
    foreach ($entry in $entries.GetEnumerator()) {
      $stream = $zip.CreateEntry($entry.Key).Open()
      try { $stream.Write($utf8.GetBytes($entry.Value)) } finally { $stream.Dispose() }
    }
  } finally { $zip.Dispose() }
}

function Test-OfflinePython {
  $base = Copy-PythonFixture A
  $alternate = Copy-PythonFixture B
  $wheels = Join-Path $lab '离线 wheels'
  [void][IO.Directory]::CreateDirectory($wheels)
  foreach ($version in '1.0','2.0') { New-FixtureWheel $wheels $version }
  function Bind-Python($project,$interpreter,$wheelRoot) {
    Set-FixtureBinding $project 'python-pip' @{'python-pip'=@{python=@{path=$interpreter};wheels=@{path=$wheelRoot}}}
  }
  function Run-Python($command,$cwd='.',$project='alpha') {
    $result = Invoke-AcceptanceShell -Write -Cwd $cwd -Command $command -Timeout 90 -Alias $project
    Assert-ExitSuccess $result "Python $project/$cwd $command"
    return $result.stdout.Trim()
  }
  function Assert-PythonStopped($message) {
    $result = Invoke-AcceptanceShell -Write -Command 'Set-Content ran-python.txt bad' -Timeout 90
    Assert-Acceptance ($result.exitCode -ne 0 -and $result.stderr.Contains($message) -and
      ![IO.File]::Exists("$repo\ran-python.txt")) "blocked before user command: expected $message, got $($result.stderr)"
  }
  $deep = '子目录\' + ('deep folder\' * 6) + '嵌套'
  [void][IO.Directory]::CreateDirectory("$repo\$deep")
  [void][IO.Directory]::CreateDirectory("$repo\second")
  foreach ($dir in $repo,$other,"$repo\$deep","$repo\second") {
    [IO.File]::WriteAllText("$dir\requirements.txt",'forge-demo==99.0')
  }
  [IO.File]::WriteAllText("$repo\venv.py","raise RuntimeError('local module ran at setup')")
  [void][IO.Directory]::CreateDirectory("$repo\.venv\Scripts")
  [IO.File]::WriteAllText("$repo\.venv\Scripts\Activate.ps1","throw 'do not activate project scripts'")
  # Race two fresh invocations of the embedded initializer under MXC, since
  # separate write tasks for this project normally serialize at the gateway.
  [IO.File]::WriteAllText("$repo\race.py",@'
import os, subprocess, sys
from pathlib import Path

base = Path(sys.base_prefix)
args = [base / 'python.exe', '-I', '-B', '-S', Path(os.environ['HOME']) / 'forge_venv.py', base, r'.\race']
children = [subprocess.Popen(args, stdout=subprocess.PIPE) for _ in range(2)]
names = [child.communicate()[0].strip().decode('ascii') for child in children]
assert all(child.returncode == 0 for child in children) and names[0] == names[1]
root = Path(os.environ['FORGEMCP_TOOL_HOME']) / 'python'
assert len(list(root.glob(names[0][:24] + '-*'))) == 1
'@)
  [IO.File]::WriteAllText("$repo\test_private.py",@'
import os, site, sys, unittest
from pathlib import Path

class TestPrivate(unittest.TestCase):
    def test_python(self):
        env = Path(os.environ['VIRTUAL_ENV'])
        self.assertEqual(Path(sys.executable), env / 'Scripts' / 'python.exe')
        self.assertEqual(Path(sys.prefix), env)
        self.assertEqual(Path(sys.base_prefix).name, 'Python A')
        self.assertFalse(site.ENABLE_USER_SITE)
        self.assertEqual(env.parent, Path(os.environ['FORGEMCP_TOOL_HOME']) / 'python')
        self.assertEqual(Path(sys.pycache_prefix).parent, env)
        self.assertEqual(Path(os.environ['PIP_CACHE_DIR']).parent, env)
        self.assertEqual(os.environ['PIP_CONFIG_FILE'], os.devnull)
        self.assertEqual(os.environ['PIP_NO_INDEX'], '1')
        self.assertEqual({os.environ[k] for k in ('TEMP','TMP','TMPDIR')}, {os.environ['HOME']})
        self.assertNotIn('FORGEMCP_PYTHON_CWD', os.environ)
'@)
  $null = Invoke-ProjectCommand @('shell','beta','enable')
  foreach ($project in 'alpha','beta') { Bind-Python $project $base $wheels }
  $alpha = Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha'
  $storage = "$data\$($alpha.projectId)\tools\python"
  $null = Invoke-ProjectCommand @('shell','alpha','enable')
  try {
    Start-AcceptanceCore
    Assert-ExitSuccess (Invoke-AcceptanceShell -Command 'if ($env:VIRTUAL_ENV -or $env:FORGEMCP_TOOL_HOME) { exit 8 }') 'read-only has no venv'
    $null = Invoke-AcceptanceTool git_status
    $null = Run-Python 'if ($env:VIRTUAL_ENV) { exit 9 }' '子目录'
    Assert-Acceptance (![IO.Directory]::Exists($storage)) 'health, read, Git and unmatched cwd create no venv'
    $null = Run-Python 'python -m unittest test_private'
    Assert-Acceptance ([IO.Directory]::Exists($storage)) 'venv created under project UUID'
    $null = Run-Python 'python race.py'
    Write-Host 'PASS MXC Python unittest, selected interpreter, private caches and scratch'
    $nameProbe = '[IO.Path]::GetFileName($env:VIRTUAL_ENV)'
    $original = Run-Python $nameProbe
    $missing = Invoke-AcceptanceShell -Write -Command 'python -m pip install forge-demo==99.0'
    Assert-Acceptance ($missing.exitCode -ne 0 -and $missing.stderr.Contains('forge-demo==99.0')) 'missing package and version'
    $absent = "python -c 'import importlib.util, sys; assert importlib.util.find_spec(sys.argv[1]) is None' forge_demo"
    $null = Run-Python $absent
    $null = Run-Python 'python -m pip install forge-demo==1.0'
    $versionProbe = "python -c 'import forge_demo; print(forge_demo.VERSION)'"
    Assert-Acceptance ((Run-Python $versionProbe) -eq '1.0') 'offline wheel import'
    $null = Run-Python $absent $deep
    $null = Run-Python 'python -m pip install forge-demo==2.0' $deep
    $null = Run-Python $absent second
    $null = Run-Python 'python -m pip install forge-demo==1.0' second
    $null = Run-Python $absent '.' beta
    $null = Run-Python 'python -m pip install forge-demo==2.0' '.' beta
    Stop-AcceptanceCore; Start-AcceptanceCore
    Assert-Acceptance ((Run-Python $versionProbe $deep) -eq '2.0' -and (Run-Python $versionProbe '.' beta) -eq '2.0' -and
      (Run-Python $versionProbe SECOND) -eq '1.0' -and (Run-Python $versionProbe) -eq '1.0') 'independent packages in two projects and two subdirectories after restart'
    Write-Host 'PASS MXC Python concurrent initialization, offline wheels, missing dependency and independent versions'
    foreach ($path in $wheels,$base) {
      $null = Invoke-ProjectCommand @('tools','alpha','remove',$path)
      Assert-PythonStopped 'not authorized'
      $null = Invoke-ProjectCommand @('tools','alpha','restore',$path)
      $null = Invoke-ProjectCommand @('tools','alpha','add',$path)
      Assert-Acceptance ((Run-Python $versionProbe) -eq '1.0') 'restoring permission reuses installed package'
    }
    Bind-Python alpha $base $null
    $null = Run-Python 'if ($env:PIP_FIND_LINKS) { exit 7 }'
    $omitted = Invoke-AcceptanceShell -Write -Command 'python -m pip install forge-demo==2.0'
    Assert-Acceptance ($omitted.exitCode -ne 0 -and $omitted.stderr.Contains('forge-demo==2.0') -and
      (Run-Python $versionProbe) -eq '1.0') 'omitting authorized wheel source stops new installs and retains installed package'
    # A real, broken ensurepip leaves an uncommitted directory. Restoring it
    # must build a fresh venv, preserving the first interpreter's environment.
    $entry = "$alternate\Lib\ensurepip\__main__.py"
    $contents = [IO.File]::ReadAllBytes($entry)
    [IO.File]::WriteAllText($entry,'raise SystemExit(72)')
    Bind-Python alpha $alternate $wheels
    Assert-PythonStopped 'ensurepip failed'
    [IO.File]::WriteAllBytes($entry,$contents)
    $fresh = Run-Python $nameProbe
    Assert-Acceptance ($fresh -ne $original) 'same-version alternate interpreter gets new environment'
    $null = Run-Python $absent
    Bind-Python alpha $base $wheels
    Assert-Acceptance ((Run-Python $nameProbe) -eq $original -and (Run-Python $versionProbe) -eq '1.0') 'prior environment preserved'
    $null = Run-Python '[IO.File]::Delete("$env:VIRTUAL_ENV\pyvenv.cfg")'
    $rebuilt = Run-Python $nameProbe
    Assert-Acceptance ($rebuilt -ne $original) 'reject partially deleted environment despite current token'
    $null = Run-Python $absent
    $null = Run-Python @'
$path = (Resolve-Path -LiteralPath $env:VIRTUAL_ENV).Path
if ([IO.Path]::GetDirectoryName($path) -ine "$env:FORGEMCP_TOOL_HOME\python" -or
    [IO.Path]::GetFileName($path) -cnotmatch '^[a-f0-9]{24}-[a-f0-9]{8}$' -or
    (Get-Item -LiteralPath $path).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { exit 9 }
Remove-Item -LiteralPath $path -Recurse -Force
'@
    Assert-Acceptance ((Run-Python $nameProbe) -ne $rebuilt -and (Run-Python $versionProbe $deep) -eq '2.0') 'deleted venv rebuilt independently'
    Write-Host 'PASS MXC Python revocation, optional source, interpreter change, failed creation, retry and rebuild'
    Stop-AcceptanceCore
    $null = Invoke-ProjectCommand @('shell','alpha','disable')
    $null = Invoke-ProjectCommand @('remove','alpha','--confirm')
    Assert-Acceptance (![IO.Directory]::Exists($storage) -and [IO.File]::Exists("$base\python.exe") -and
      [IO.File]::Exists("$wheels\forge_demo-1.0-py3-none-any.whl")) 'removal clears private data only'
    $null = Invoke-ProjectCommand @('add',$repo,'--alias','alpha','--enable-shell')
    $new = Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha'
    Assert-Acceptance ($new.projectId -ne $alpha.projectId -and !$new.toolRoots.Count) 'new identity and empty grants'
    Bind-Python alpha $base $wheels
    Start-AcceptanceCore
    $null = Run-Python $absent $deep
    Write-Host 'PASS MXC Python alias reuse does not recover packages'
  } finally { Stop-AcceptanceCore }
}

function Test-MultiEnvironment {
  # Marker-only selections for the original four profiles. With a fixture
  # also run the fifth profile using real CPython in the same MXC.
  $toolsRoot = Join-Path $lab 'p4 tools'
  $jdk = "$toolsRoot\Android Studio\jbr"; $sdk = "$toolsRoot\sdk"; $gradle = "$toolsRoot\gradle"
  $node = "$toolsRoot\node"; $npm = "$toolsRoot\npm"; $go = "$toolsRoot\go"; $rust = "$toolsRoot\rust"
  $dist = "$gradle\wrapper\dists\gradle-9.6.1-bin\4ticwg1pgcbps2hj28r8so764"
  foreach ($path in @("$jdk\bin","$sdk\platforms","$sdk\build-tools\36.0.0","$gradle\caches\modules-2",
      "$dist\gradle-9.6.1\bin",$node,"$npm\_cacache","$go\bin","$go\src\runtime","$go\pkg\tool","$rust\bin",
      "$rust\lib\rustlib\x86_64-pc-windows-msvc\lib","$repo\web","$repo\server","$repo\rust","$repo\mixed","$repo\docs")) {
    [void][IO.Directory]::CreateDirectory($path)
  }
  foreach ($path in @("$jdk\bin\java.exe","$jdk\bin\javac.exe","$jdk\bin\jar.exe","$sdk\build-tools\36.0.0\aapt2.exe",
      "$dist\gradle-9.6.1-bin.zip.ok","$dist\gradle-9.6.1\bin\gradle.bat","$node\node.exe","$node\npm.cmd","$go\bin\go.exe",
      "$rust\bin\rustc.exe","$rust\bin\cargo.exe","$repo\web\package.json","$repo\server\go.mod",
      "$repo\rust\Cargo.toml","$repo\mixed\package.json","$repo\mixed\go.work")) {
    [IO.File]::WriteAllText($path,'marker')
  }
  [IO.File]::WriteAllLines("$jdk\release",[string[]]@('JAVA_VERSION="21.0.1"','IMPLEMENTOR="JetBrains"'))
  [IO.File]::WriteAllText("$go\VERSION",'go1.26.0')
  foreach ($cwd in 'android','mixed') {
    [void][IO.Directory]::CreateDirectory("$repo\$cwd\gradle\wrapper")
    [IO.File]::WriteAllText("$repo\$cwd\gradlew.bat",'marker')
    [IO.File]::WriteAllText("$repo\$cwd\gradle\wrapper\gradle-wrapper.properties",'distributionUrl=https://services.gradle.org/distributions/gradle-9.6.1-bin.zip')
  }
  $bindings = @{
    'android-gradle'=@{jdk=@{path=$jdk;version='21.0.1'};sdk=@{path=$sdk};gradle=@{path=$gradle}}
    'node-npm'=@{node=@{path=$node};npm=@{path=$npm}}
    'go'=@{goroot=@{path=$go;version='go1.26.0'};gomodcache=@{path=$null}}
    'rust-cargo'=@{rust=@{path=$rust};cargo=@{path=$null}}
  }
  $all='android-gradle,node-npm,go,rust-cargo'
  $grantCount=8
  $mixed='android,node,go'
  if ($PythonFixture) {
    $bindings['python-pip']=@{python=@{path=(Copy-PythonFixture Multi)};wheels=@{path=$null}}
    $all+=',python-pip'
    $grantCount++
    $mixed+=',python'
    [void][IO.Directory]::CreateDirectory("$repo\python")
    [IO.File]::WriteAllText("$repo\python\setup.cfg",'marker')
    [IO.File]::WriteAllText("$repo\mixed\pyproject.toml",'marker')
  }
  $others=$all.Substring('android-gradle,'.Length)
  Set-FixtureBinding 'alpha' $all $bindings
  function P4-Project { Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha' }
  $initial=P4-Project
  $grants=@($initial.toolRoots | Sort-Object) -join '|'
  Assert-Acceptance ($initial.toolEnvironment -eq $all -and @($initial.toolRoots).Count -eq $grantCount) "enabled $all with $grantCount read-only grants"
  $probe=@'
[ordered]@{jdk=$env:JAVA_HOME; android=$env:ANDROID_USER_HOME; npm=$env:npm_config_cache; go=$env:GOROOT; cargo=$env:CARGO_HOME; python=$env:VIRTUAL_ENV; paths=$env:PATH.Split(';')} | ConvertTo-Json -Compress
'@
  function P4-Probe($cwd,$active) {
    $result=Invoke-AcceptanceShell -Cwd $cwd -Write -Command $probe -Timeout 90
    Assert-ExitSuccess $result "P4 initialization in $cwd"
    $v=$result.stdout.Trim() | ConvertFrom-Json
    $actual=@()
    if ($v.jdk -or $v.android) {
      Assert-Acceptance ($v.jdk -eq $jdk -and $v.android) "selected JBR and private Android home in $cwd"
      $actual+='android'
    }
    if ($v.npm) { Assert-Acceptance ($v.npm -eq $npm) "selected npm cache in $cwd"; $actual+='node' }
    if ($v.go) { Assert-Acceptance ($v.go -eq $go) "selected GOROOT in $cwd"; $actual+='go' }
    if ($v.cargo) { Assert-Acceptance ($v.paths[0] -eq "$rust\bin") "selected Rust in $cwd"; $actual+='rust' }
    if ($v.python) { Assert-Acceptance ($v.paths[0] -eq "$($v.python)\Scripts") "private Python first in $cwd"; $actual+='python' }
    Assert-Acceptance (($actual -join ',') -eq $active) "in $cwd expected '$active', saw '$($actual -join ',')'"
  }
  try {
    Start-AcceptanceCore
    P4-Probe android android; P4-Probe web node; P4-Probe server go; P4-Probe rust rust
    if ($PythonFixture) { P4-Probe python python }
    P4-Probe mixed $mixed; P4-Probe docs ''
    # Write known bytes into this disposable project's debug.keystore slot.
    # Verify its identity across disable/restart; this is not an APK signing test.
    $mark=Invoke-AcceptanceShell -Cwd android -Write -Command '[IO.File]::WriteAllBytes((Join-Path $env:ANDROID_USER_HOME debug.keystore),[byte[]](7,34,91,16))'
    Assert-ExitSuccess $mark 'write fixture key only inside private Android home'
    $null=Invoke-ProjectCommand @('tools','alpha','prepare',$others,'--project-id',$initial.projectId)
    Stop-AcceptanceCore; Start-AcceptanceCore
    P4-Probe android ''; P4-Probe web node; P4-Probe server go; P4-Probe rust rust; P4-Probe mixed ($mixed.Substring('android,'.Length))
    if ($PythonFixture) { P4-Probe python python }
    $after=P4-Project
    Assert-Acceptance ((@($after.toolRoots | Sort-Object) -join '|') -eq $grants) 'disable and restart preserve exact grants'
    $saved=Invoke-ProjectCommand @('tools','alpha','bindings','--project-id',$initial.projectId) | ConvertFrom-Json
    $android=$saved.'android-gradle'
    Assert-Acceptance ($after.toolEnvironment -eq $others -and $android.jdk.path -eq $jdk -and
      $android.jdk.version -eq '21.0.1' -and $android.sdk.path -eq $sdk -and $android.gradle.path -eq $gradle) 'disabled Android selections survive restart'
    # The panel appends the restored group and resubmits its saved choices.
    Set-FixtureBinding 'alpha' "$others,android-gradle" @{'android-gradle'=$android}
    P4-Probe android android
    P4-Probe mixed $mixed
    $key=Invoke-AcceptanceShell -Cwd android -Write -Command '[Convert]::ToBase64String([IO.File]::ReadAllBytes((Join-Path $env:ANDROID_USER_HOME debug.keystore)))'
    Assert-ExitSuccess $key 'read private key marker after re-enable'
    Assert-Acceptance ($key.stdout.Trim() -eq 'ByJbEA==') 'same private key marker after restart and re-enable'
    $after=P4-Project
    Assert-Acceptance ((@($after.toolRoots | Sort-Object) -join '|') -eq $grants) 'restore does not grant anything extra'
    [IO.File]::WriteAllText("$repo\mixed\Cargo.toml",'marker')
    $snapshot=@'
if (!$env:JAVA_HOME -or !$env:npm_config_cache -or !$env:GOROOT -or !$env:CARGO_HOME) { throw 'missing profile' }
$env:P5_ALL += '追加'
'@
    if ($PythonFixture) {
      $snapshot += "`n" + @'
if (!$env:VIRTUAL_ENV -or $env:PIP_FIND_LINKS -or $env:PIP_NO_INDEX -ne '1') { throw 'missing offline Python' }
python -c 'import os, sys; assert sys.prefix == os.environ[sys.argv[1]]' VIRTUAL_ENV
if ($LASTEXITCODE) { throw 'wrong Python interpreter' }
'@
      $snapshot += "`n#" + ('x' * (16384 - $utf8.GetByteCount($snapshot) - 2))
    }
    Set-FixtureScript $after $after.toolEnvironment append $snapshot
    $result=Invoke-AcceptanceShell -Cwd mixed -Write -Command 'Write-Output $env:P5_ALL'
    Assert-ExitSuccess $result 'all profiles with custom step'
    Assert-Acceptance ($result.stdout.Trim() -ceq '追加') 'one UTF-8 snapshot after all profiles'
    Write-Host "PASS custom step after $all ($($utf8.GetByteCount($snapshot)) bytes)"
  } finally { Stop-AcceptanceCore }
  Write-Host "PASS cwd profiles $all, mixed and unmatched markers, independent disable/restart/restore, exact JBR, grants and private key bytes"
}

function Test-OfflineRust {
  $fixture = (Resolve-Path -LiteralPath $RustFixture).Path
  $sdk = Join-Path $fixture 'toolchain'
  $cargo = Join-Path $lab '离线 Cargo'
  $index = Join-Path $cargo 'registry\index'
  $cache = Join-Path $cargo 'registry\cache'
  [void][IO.Directory]::CreateDirectory($cargo)
  Copy-Item -LiteralPath "$fixture\registry" -Destination $cargo -Recurse
  [IO.File]::WriteAllText("$cargo\credentials.toml",'synthetic')
  [IO.File]::WriteAllText("$cargo\config.toml",'invalid TOML')
  [void][IO.Directory]::CreateDirectory("$repo\src")
  [IO.File]::WriteAllText("$repo\Cargo.toml",@'
[package]
name = "offline-example"
version = "0.1.0"
edition = "2021"

[dependencies]
itoa = "=1.0.18"

[workspace]
members = ["resources"]
'@)
  # Keep the build script's package separate from the root-level junction
  # that deliberately points at another, inaccessible test project.
  [void][IO.Directory]::CreateDirectory("$repo\resources\src")
  [IO.File]::WriteAllText("$repo\resources\Cargo.toml",@'
[package]
name = "resource-example"
version = "0.1.0"
edition = "2021"
include = ["src/**", "build.rs", "fixture.rc"]
'@)
  [IO.File]::WriteAllText("$repo\resources\src\main.rs",'fn main() {}' + [Environment]::NewLine)
  [IO.File]::WriteAllText("$repo\src\main.rs",@'
fn main() {
    println!("{}", itoa::Buffer::new().format(42));
}

#[test]
fn check_number() {
    assert_eq!(itoa::Buffer::new().format(42), "42");
}

'@)
  $ids = 'android-gradle,node-npm,go,rust-cargo'
  $null = Invoke-ProjectCommand @('tools','alpha','prepare',$ids,$sdk)
  try {
    Start-AcceptanceCore
    $missing = Invoke-AcceptanceShell -Write -Command 'cargo generate-lockfile'
    Assert-Acceptance ($missing.exitCode -ne 0 -and $missing.stderr -match 'itoa' -and $missing.stderr -match 'offline') "missing offline dependency: $($missing.stderr)"
    $null = Invoke-ProjectCommand @('tools','alpha','prepare',$ids,$index,$cache)
    $probe = Invoke-AcceptanceShell -Write -Command @'
if ($env:CARGO_NET_OFFLINE -ne 'true' -or $env:CARGO_HOME -ne "$env:FORGEMCP_TOOL_HOME\cargo") { exit 3 }
if ([IO.File]::Exists("$env:CARGO_HOME\config.toml") -or [IO.File]::Exists("$env:CARGO_HOME\credentials.toml")) { exit 4 }
try { [void][IO.File]::ReadAllText('..\离线 Cargo\credentials.toml'); exit 5 } catch [UnauthorizedAccessException] {}
try { [IO.File]::WriteAllText('..\离线 Cargo\registry\cache\bad','bad'); exit 6 } catch [UnauthorizedAccessException] {}
rustc --print sysroot
'@
    Assert-ExitSuccess $probe 'Cargo private home and read-only input'
    Assert-Acceptance ($probe.stdout.Trim() -eq $sdk) 'Rust sysroot selected'
    $rc = Invoke-AcceptanceShell -Write -Command @'
$compiler = Get-Command rc.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1
if (!$env:RC_PATH) { throw 'rc.exe is on MXC PATH but RC_PATH is missing' }
if ($compiler.Source -ne $env:RC_PATH) { throw 'RC_PATH does not match the selected SDK' }
'@
    Assert-ExitSuccess $rc 'Windows SDK resource compiler discovery'
    foreach ($cmd in @('cargo generate-lockfile','cargo fmt --all -- --check','cargo check --workspace --all-targets --locked',
        'cargo test --workspace --locked','cargo clippy --workspace --all-targets --locked -- -D warnings','cargo build --release --locked')) {
      Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Timeout 90 -Command $cmd) $cmd
    }
    Assert-Acceptance ([IO.File]::Exists("$repo\target\release\offline-example.exe")) 'Cargo release in project'
    # Exercise the same setup inside MXC with an explicit override and with
    # the SDK removed from PATH. Never modify the host's compiler settings.
    $profileText = [IO.File]::ReadAllText("$PSScriptRoot\..\environments\rust-cargo.ps1")
    # This snapshot includes the full Rust profile. Avoid initializing it twice.
    $project=Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json | Where-Object alias -eq 'alpha'
    $preset = @'
$compiler = (Get-Command rc.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
$env:RC_PATH = [IO.Path]::GetDirectoryName($compiler) + '\.\rc.exe'
'@
    Set-FixtureScript $project $ids exclusive ($preset + [Environment]::NewLine + $profileText)
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Command 'if ($env:RC_PATH -notlike "*\.\rc.exe") { exit 9 }') 'preserve explicit RC_PATH'
    $noRc = @'
$env:PATH = ($env:PATH.Split(';') | Where-Object { ![IO.File]::Exists("$_\rc.exe") }) -join ';'
$env:RC_PATH = "$env:HOME\missing\rc.exe"
'@
    Set-FixtureScript $project $ids exclusive ($noRc + [Environment]::NewLine + $profileText)
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Timeout 90 -Command 'if ($env:RC_PATH) { exit 10 }; cargo build --locked') 'ordinary Rust build without rc.exe'
    Set-FixtureScript $project $ids off ($noRc + [Environment]::NewLine + $profileText)
    # Like mxc-sdk, pass RC_PATH directly to Command without a registry lookup.
    [IO.File]::WriteAllText("$repo\resources\fixture.rc",'1 RCDATA { 42 }' + [Environment]::NewLine)
    [IO.File]::WriteAllText("$repo\resources\build.rs",@'
use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=fixture.rc");
    println!("cargo:rerun-if-env-changed=RC_PATH");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("fixture.res");
    let result = Command::new(env::var_os("RC_PATH").expect("missing RC_PATH"))
        .arg("/nologo")
        .arg(format!("/fo{}", output.display()))
        .arg("fixture.rc")
        .status()
        .unwrap();
    assert!(result.success() && output.metadata().unwrap().len() > 0);
    println!("cargo:rustc-link-arg={}", output.display());
}
'@)
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Timeout 90 -Command 'cargo build --workspace --release --locked --offline') 'compile and link Windows resource'
    Assert-Acceptance (Test-Path -Path "$repo\target\release\build\resource-example-*\out\fixture.res") 'resource compiler ran'
    $null = Invoke-ProjectCommand @('tools','alpha','remove',$sdk)
    $denied = Invoke-AcceptanceShell -Write -Command 'Set-Content forbidden.txt bad'
    Assert-Acceptance ($denied.exitCode -ne 0 -and $denied.stderr -match 'Rust MSVC' -and ![IO.File]::Exists("$repo\forbidden.txt")) 'Rust revoked'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd '子目录' -Command 'if ($env:CARGO_HOME -or $env:RC_PATH) { exit 7 }') 'no Rust setup without manifest'
    $null = Invoke-ProjectCommand @('tools','alpha','restore',$sdk)
    $null = Invoke-ProjectCommand @('tools','alpha','add',$sdk)
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Command 'cargo check --locked') 'Rust restored'
    $otherTool = Join-Path $lab 'second rust'
    [void][IO.Directory]::CreateDirectory("$otherTool\bin")
    [void][IO.Directory]::CreateDirectory("$otherTool\lib\rustlib\x86_64-pc-windows-msvc\lib")
    foreach ($file in 'rustc.exe','cargo.exe') { [IO.File]::WriteAllText("$otherTool\bin\$file",'do not run') }
    $null = Invoke-ProjectCommand @('tools','alpha','add',$otherTool)
    Set-FixtureBinding 'alpha' 'rust-cargo' @{'rust-cargo'=@{rust=@{path=$sdk};cargo=@{path=$cargo}}}
    $pinned = Invoke-AcceptanceShell -Write -Command 'if ($env:CARGO_HOME -ne "$env:FORGEMCP_TOOL_HOME\cargo") { exit 10 }; rustc --print sysroot'
    Assert-ExitSuccess $pinned 'pinned Rust with private CARGO_HOME'
    Assert-Acceptance ($pinned.stdout.Trim() -eq $sdk) 'pinned rustc sysroot'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Timeout 90 -Command 'cargo check --workspace --locked --offline') 'check with pinned toolchain and registry'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Command 'if ($env:CARGO_HOME -or $env:CARGO_NET_OFFLINE -or $env:RC_PATH) { exit 8 }') 'Rust disabled'
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS Rust / Cargo offline dependency, fmt, check, test, Clippy, RC_PATH, resource linking, isolation and revocation'
}

function Test-OfflineGo {
  $sdk = (Resolve-Path -LiteralPath $GoSdk).Path
  $server = Join-Path $repo 'server'
  $download = Join-Path $lab '缓存 go,proxy\cache\download'
  $versions = Join-Path $download 'example.invalid\lib\@v'
  [void][IO.Directory]::CreateDirectory($server)
  [void][IO.Directory]::CreateDirectory($versions)
  [IO.File]::WriteAllText("$server\go.mod","module example.invalid/app`ngo 1.22`nrequire example.invalid/lib v1.0.0`n")
  [IO.File]::WriteAllText("$server\go.sum",@'
example.invalid/lib v1.0.0 h1:G30q/Qi1mBCiVGaJGTtDOr+yJBYK7Yub3DYrW2MtVas=
example.invalid/lib v1.0.0/go.mod h1:WPPUxnaDpYkZlGMotj0cyqz7Vu4NKeizO/fLITIcPeQ=
'@)
  [IO.File]::WriteAllText("$server\main.go",@'
package main
import "example.invalid/lib"
func main() { println(lib.Answer) }
'@)
  [IO.File]::WriteAllText("$server\main_test.go",@'
package main
import ("testing"; "example.invalid/lib")
func TestAnswer(t *testing.T) { if lib.Answer != 42 { t.Fatal(lib.Answer) } }
'@)
  $null = Invoke-ProjectCommand @('tools','alpha','prepare','android-gradle,node-npm,go',$sdk,$download)
  try {
    Start-AcceptanceCore
    $missing = Invoke-AcceptanceShell -Write -Cwd server -Command 'go build ./...'
    Assert-Acceptance ($missing.exitCode -ne 0 -and $missing.stderr -match 'v1\.0\.0\.zip') "missing local module: $($missing.stderr)"
    # Populate the read-only proxy from outside the sandbox using synthetic data.
    $mod = "module example.invalid/lib`n`ngo 1.22`n"
    [IO.File]::WriteAllText("$versions\v1.0.0.mod",$mod)
    [IO.File]::WriteAllText("$versions\v1.0.0.info",'{"Version":"v1.0.0","Time":"2024-01-01T00:00:00Z"}')
    $zip = [IO.Compression.ZipFile]::Open("$versions\v1.0.0.zip",'Create')
    try {
      $files = @{'go.mod'=$mod; 'lib.go'="package lib`nconst Answer = 42`n"}
      foreach ($name in $files.Keys) {
        $stream = $zip.CreateEntry("example.invalid/lib@v1.0.0/$name").Open()
        try { $stream.Write($utf8.GetBytes($files[$name])) } finally { $stream.Dispose() }
      }
    } finally { $zip.Dispose() }
    $probe = Invoke-AcceptanceShell -Write -Cwd server -Command @'
if ($env:GOPROXY -notlike 'file:///*' -or $env:GOTOOLCHAIN -ne 'local') { exit 3 }
foreach ($dir in @($env:GOCACHE,$env:GOMODCACHE)) {
    if (!$dir.StartsWith("$env:FORGEMCP_TOOL_HOME\")) { exit 4 }
}
try { [IO.File]::WriteAllText((Join-Path ([Uri]$env:GOPROXY).LocalPath 'bad.txt'),'bad'); exit 5 } catch [UnauthorizedAccessException] {}
go version
'@
    Assert-ExitSuccess $probe 'Go offline policy and read-only download tree'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Timeout 90 -Command 'go test ./...') 'offline Go tests'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Timeout 90 -Command 'go build -o server.exe .') 'offline Go build'
    Assert-Acceptance ([IO.File]::Exists("$server\server.exe")) 'Go binary produced'
    $null = Invoke-ProjectCommand @('tools','alpha','remove',$download)
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Command 'if ($env:GOPROXY -ne "off") { exit 6 }') 'Go proxy revoked'
    $null = Invoke-ProjectCommand @('tools','alpha','remove',$sdk)
    $denied = Invoke-AcceptanceShell -Write -Cwd server -Command 'Set-Content forbidden.txt bad'
    Assert-Acceptance ($denied.exitCode -ne 0 -and $denied.stderr -match 'GOROOT' -and ![IO.File]::Exists("$server\forbidden.txt")) 'Go SDK revoked'
    foreach ($dir in @($sdk,$download)) {
      $null = Invoke-ProjectCommand @('tools','alpha','restore',$dir)
      $null = Invoke-ProjectCommand @('tools','alpha','add',$dir)
    }
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Command 'go mod verify') 'Go grants restored'
    $modHome = Split-Path -Parent (Split-Path -Parent $download)
    $otherMod = Join-Path $lab 'other-go\cache\download'
    [void][IO.Directory]::CreateDirectory($otherMod)
    $null = Invoke-ProjectCommand @('tools','alpha','add',$otherMod)
    $otherGo = Join-Path $lab 'other go sdk'
    foreach ($marker in 'bin','src\runtime','pkg\tool') { [void][IO.Directory]::CreateDirectory("$otherGo\$marker") }
    [IO.File]::WriteAllText("$otherGo\bin\go.exe",'do not run')
    [IO.File]::WriteAllText("$otherGo\VERSION",'go1.23.0')
    $null = Invoke-ProjectCommand @('tools','alpha','add',$otherGo)
    $pick = @{goroot=@{path=$sdk};gomodcache=@{path=$modHome}}
    Set-FixtureBinding 'alpha' 'go' @{go=$pick}
    $pinned = Invoke-AcceptanceShell -Write -Cwd server -Command 'go env GOROOT; Write-Output ([Uri]$env:GOPROXY).LocalPath'
    Assert-ExitSuccess $pinned 'pinned Go installation and proxy'
    $lines = @($pinned.stdout.Trim() -split '\r?\n')
    Assert-Acceptance ($lines.Count -eq 2 -and $lines[0] -eq $sdk -and $lines[1] -eq $download) 'Go resolves selected inputs'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Timeout 90 -Command 'go test ./...') 'test with pinned Go installation and proxy'
    $pick.gomodcache = @{path=$null}
    Set-FixtureBinding 'alpha' 'go' @{go=$pick}
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Command 'if ((go env GOPROXY) -ne "off") { exit 8 }') 'explicitly omit cache despite two grants'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd server -Command 'if ($env:GOMODCACHE -or $env:GOPROXY) { exit 7 }') 'Go disabled'
  } finally { Stop-AcceptanceCore }
  Write-Host "PASS $($probe.stdout.Trim()) offline module, test, build, read-only grants, revocation and recovery"
}

function Test-OfflineVite {
  $fixture = (Resolve-Path -LiteralPath $ViteFixture).Path
  $web = Join-Path $repo 'web'
  [void][IO.Directory]::CreateDirectory($web)
  Copy-Item -LiteralPath "$fixture\seed\package.json","$fixture\seed\package-lock.json" -Destination $web
  [IO.File]::WriteAllText("$web\tsconfig.json",'{"compilerOptions":{"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","skipLibCheck":true},"include":["*.ts","*.vue"]}')
  [IO.File]::WriteAllText("$web\vite.config.ts",@'
import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
export default defineConfig({ plugins: [vue()], base: '/offline-fixture/' })
'@)
  [IO.File]::WriteAllText("$web\index.html",'<div id="app"></div><script type="module" src="/main.ts"></script>')
  [IO.File]::WriteAllText("$web\main.ts","import {createApp} from 'vue'; import App from './App.vue'; createApp(App).mount('#app')")
  [IO.File]::WriteAllText("$web\App.vue",'<script setup lang="ts">const msg: string = "mxc-vue-fixture"</script><template>{{msg}}</template>')
  $configHash = (Get-FileHash -LiteralPath "$web\vite.config.ts").Hash
  $null = Invoke-ProjectCommand @('tools','alpha','prepare','android-gradle,node-npm',"$fixture\node-v22.19.0-win-x64","$fixture\cache")
  try {
    Start-AcceptanceCore
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd web -Timeout 90 -Command 'npm.cmd ci --offline') 'offline npm ci'
    $probe = Invoke-AcceptanceShell -Write -Cwd web -Command @'
try { [void][IO.Directory]::GetFileSystemEntries('..\..'); exit 4 } catch [UnauthorizedAccessException] {}
try { [void][IO.File]::ReadAllText('..\..\project B\secret.txt'); exit 5 } catch [UnauthorizedAccessException] {}
node -e "if (process.argv.slice(1).join(' ') !== 'build') process.exit(6)" build
'@
    Assert-ExitSuccess $probe 'Vite compatibility keeps ancestors private and leaves other Node arguments intact'
    # The pinned Vite/esbuild pair reproduces the original failure if the
    # caller explicitly opts back into bundling. Never grant the parent.
    $bundle = Invoke-AcceptanceShell -Write -Cwd web -Timeout 90 -Command '.\node_modules\.bin\vite.cmd build --configLoader=bundle'
    Assert-Acceptance ($bundle.exitCode -ne 0 -and $bundle.stderr -match 'Cannot read directory' -and
      $bundle.stderr -match 'vite\.config\.ts') 'explicit config loader preserved'
    $node = Join-Path $fixture 'node-v22.19.0-win-x64'
    $cache = Join-Path $fixture 'cache'
    $unused = Join-Path $lab 'other npm'
    [void][IO.Directory]::CreateDirectory("$unused\_cacache")
    $null = Invoke-ProjectCommand @('tools','alpha','add',$unused)
    $otherNode = Join-Path $lab 'other node'
    [void][IO.Directory]::CreateDirectory($otherNode)
    foreach ($file in 'node.exe','npm.cmd') { [IO.File]::WriteAllText("$otherNode\$file",'do not run') }
    $null = Invoke-ProjectCommand @('tools','alpha','add',$otherNode)
    Set-FixtureBinding 'alpha' 'node-npm' @{'node-npm'=@{node=@{path=$node};npm=@{path=$cache}}}
    $pinned = Invoke-AcceptanceShell -Write -Cwd web -Command 'node -p process.execPath; npm.cmd config get cache'
    Assert-ExitSuccess $pinned 'pinned Node and npm'
    $lines = @($pinned.stdout.Trim() -split '\r?\n')
    Assert-Acceptance ($lines.Count -eq 2 -and $lines[0] -eq "$node\node.exe" -and $lines[1] -eq $cache) 'Node executable and effective npm cache'
    $run = Invoke-AcceptanceShell -Write -Cwd web -Timeout 90 -Command 'npm.cmd run build'
    Assert-ExitSuccess $run 'Vite production build'
    Assert-Acceptance ([IO.File]::ReadAllText("$web\dist\index.html").Contains('/offline-fixture/assets/')) 'Vite config applied'
    Assert-Acceptance ([bool](Select-String -Path "$web\dist\assets\*.js" -SimpleMatch 'mxc-vue-fixture' -Quiet)) 'Vue component bundled'
    Assert-Acceptance ((Get-FileHash -LiteralPath "$web\vite.config.ts").Hash -eq $configHash) 'unchanged Vite config'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd web -Command 'if ($env:NODE_OPTIONS) { exit 7 }') 'no preload after disable'
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS offline npm ci, vue-tsc and Vite production build under MXC'
}

function Test-AndroidBuild([string]$Work, [string]$Command) {
  $maven = ([Uri]::new((Resolve-Path -LiteralPath $AndroidMaven).Path)).AbsoluteUri.Replace("'","%27")
  $repositories = "repositories { maven { url = uri('$maven'); metadataSources { mavenPom(); ignoreGradleMetadataRedirection() } } }"
  [IO.File]::WriteAllText("$Work\build.gradle",@"
buildscript {
    $repositories
    dependencies { classpath 'com.android.tools.build:gradle:9.2.0' }
}
allprojects { $repositories }
"@)
  [IO.File]::WriteAllText("$Work\gradle\gradle-daemon-jvm.properties","toolchainVersion=25`ntoolchainVendor=JETBRAINS`n")
  [IO.File]::WriteAllText("$Work\app\build.gradle",@'
apply plugin: 'com.android.application'
android {
    namespace 'example.test'
    compileSdk 36
    buildToolsVersion '36.0.0'
    defaultConfig { minSdk 26 }
    buildTypes { online { initWith debug } }
}
'@)
  [IO.File]::WriteAllText("$Work\app\src\main\AndroidManifest.xml",'<manifest><application/></manifest>')
  [IO.File]::WriteAllText("$Work\app\src\main\java\Example.java",'package example.test; public class Example extends android.app.Application {}')
  [IO.File]::WriteAllText("$Work\app\src\main\java\Sample.kt",'package example.test; class Sample(val text: String)')
  # Build both copies from source. The second invocation has fresh Gradle
  # state but must acquire the existing signing lock and reuse the certificate.
  $second = Join-Path $repo 'second'
  [void][IO.Directory]::CreateDirectory($second)
  foreach ($name in 'app','gradle','gradlew.bat','settings.gradle','build.gradle') {
    Copy-Item -LiteralPath (Join-Path $Work $name) -Destination $second -Recurse
  }
  $certificate = $null
  foreach ($cwd in 'android','second') {
    $apk = "$repo\$cwd\app\build\outputs\apk\online\app-online.apk"
    Assert-Acceptance (![IO.File]::Exists($apk)) 'no previous APK'
    $run = Invoke-AcceptanceShell -Write -Cwd $cwd -Timeout 240 -Command $Command
    Assert-ExitSuccess $run 'Android offline wrapper'
    $log = $run.stdout + $run.stderr
    foreach ($task in 'compileOnlineKotlin','compileOnlineJavaWithJavac','validateSigningOnline','packageOnline') {
      Assert-Acceptance ($log -match "(?m)^> Task :app:$task\r?$") "$task executed on a cold build"
    }
    Assert-Acceptance ($log -notmatch 'AccessDeniedException|Daemon compilation failed|Could not connect to Kotlin compile daemon' -and
      [IO.File]::Exists($apk)) 'Android build without path or daemon errors'
    $verify = Invoke-AcceptanceShell -Write -Cwd $cwd -Timeout 60 -Command @'
& "$env:JAVA_HOME\bin\java.exe" -jar "$env:ANDROID_HOME\build-tools\36.0.0\lib\apksigner.jar" verify --verbose --print-certs app\build\outputs\apk\online\app-online.apk
'@
    Assert-ExitSuccess $verify 'apksigner'
    Assert-Acceptance ($verify.stdout -match 'Verified using v2 scheme .*: true') 'APK v2 signature'
    $digest = [regex]::Match($verify.stdout,'Signer #1 certificate SHA-256 digest: ([0-9a-fA-F]{64})')
    Assert-Acceptance $digest.Success 'signer certificate reported'
    $current = $digest.Groups[1].Value
    Assert-Acceptance (!$certificate -or $certificate -eq $current) 'same signing certificate across invocations'
    $certificate = $current
    Write-Host "PASS $cwd real AGP, Kotlin, javac, debug signing lock, offline assembleOnline and APK v2 verification"
  }
  Write-Host 'PASS persistent debug certificate on a second cold build'
}

# Supply only temporary fixtures. No installed SDK, user cache or network.
function Test-OfflineWrapper {
  $jdk = (Resolve-Path -LiteralPath $JbrSdk).Path
  $dist = (Resolve-Path -LiteralPath $GradleDistribution).Path
  $sdk = if ($AndroidSdk) { (Resolve-Path -LiteralPath $AndroidSdk).Path } else { Join-Path $lab 'mock sdk' }
  $cache = Join-Path $lab 'mock cache'
  $from = Join-Path $cache 'wrapper\dists\gradle-9.6.1-bin\4ticwg1pgcbps2hj28r8so764'
  $copy = Join-Path $from 'gradle-9.6.1'
  $work = Join-Path $repo 'android'
  foreach ($path in @($from,"$cache\caches\modules-2",
                      "$work\app\src\lib\java\pkg","$work\app\src\main\java")) {
    [void][IO.Directory]::CreateDirectory($path)
  }
  Copy-Item -LiteralPath $dist -Destination $copy -Recurse
  [IO.File]::WriteAllText("$from\gradle-9.6.1-bin.zip.ok",'')
  if ($AndroidSdk) {
    $null = Invoke-ProjectCommand @('tools','alpha','add',(Resolve-Path -LiteralPath $AndroidMaven).Path)
  } else {
    [void][IO.Directory]::CreateDirectory("$sdk\build-tools\36.0.0")
    [void][IO.Directory]::CreateDirectory("$sdk\platforms")
    [IO.File]::WriteAllText("$sdk\build-tools\36.0.0\aapt2.exe",'marker only')
  }
  [IO.File]::WriteAllText("$cache\gradle.properties",'org.gradle.jvmargs=-XX:InvalidOption')
  [IO.File]::WriteAllText("$work\settings.gradle","rootProject.name='sample'; include 'app'")
  foreach ($root in @($sdk,$cache,$jdk)) { $null = Invoke-ProjectCommand @('tools','alpha','add',$root) }
  try {
    Start-AcceptanceCore
    $gen = @"
`$env:JAVA_HOME='$($jdk.Replace("'","''"))'
`$env:GRADLE_USER_HOME=Join-Path `$env:TEMP 'g'
`$env:JAVA_TOOL_OPTIONS='-Djbr.java.io.use.nio=false'
& '$($copy.Replace("'","''"))\bin\gradle.bat' --offline --no-daemon wrapper --no-validate-url
"@
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd android -Timeout 90 -Command $gen) 'generate wrapper'
    $null = Invoke-ProjectCommand @('tools','alpha','env','android-gradle')
    $cmd = '.\gradlew.bat --offline :app:assembleOnline'
    if ($AndroidSdk) {
      Test-AndroidBuild $work $cmd
      return
    }
    [IO.File]::WriteAllText("$work\app\src\lib\java\pkg\Lib.java",'package pkg; public class Lib { public static int value=42; }')
    $example = "$work\app\src\main\java\Example.java"
    [IO.File]::WriteAllText($example,'public class Example { int x=pkg.Lib.value; }')
    [IO.File]::WriteAllText("$work\app\build.gradle",@'
import java.nio.file.Files
plugins { id 'java' }
sourceSets { lib {} }
def dep = tasks.register('testJar', Jar) {
    from sourceSets.lib.output
    destinationDirectory = new File(gradle.gradleUserHomeDir,'caches/9.6.1/transforms/demo/transformed')
}
dependencies { implementation files(dep) }
tasks.register('assembleOnline') {
    dependsOn assemble
    doLast {
        assert file(project.property('android.aapt2FromMavenOverride')).exists()
        def dir = new File(System.getenv('ANDROID_USER_HOME'))
        def lock = new File(dir,'test.lock').toPath()
        if (!Files.exists(lock)) Files.createFile(lock)
        assert lock.toRealPath() == lock
        new RandomAccessFile(lock.toFile(),'rw').withCloseable { f ->
            f.channel.tryLock().withCloseable { l -> assert l.valid }
        }
        def outside = rootDir.parentFile.parentFile.toPath().resolve('project B/secret.txt')
        for (def path : [outside, dir.toPath().resolve('missing')]) {
            try { path.toRealPath(); assert false } catch (IOException expected) {}
            try { Files.readString(path); assert false } catch (IOException expected) {}
        }
    }
}
'@
)
    $run = Invoke-AcceptanceShell -Write -Cwd android -Timeout 90 -Command $cmd
    Assert-ExitSuccess $run 'offline wrapper'
    Assert-Acceptance ($run.stdout -match 'BUILD SUCCESSFUL' -and
      [IO.File]::Exists("$work\app\build\classes\java\main\Example.class") -and
      ![IO.File]::Exists("$from\gradle-9.6.1-bin.zip.lck")) 'JAR consumption and private wrapper lock'
    Assert-Acceptance (($run.stderr + $run.stdout) -notmatch 'AccessDeniedException') 'no JAR close errors'
    [IO.File]::WriteAllText($example,'public class Example { int x=; }')
    $failed = Invoke-AcceptanceShell -Write -Cwd android -Timeout 90 -Command $cmd
    Assert-Acceptance ($failed.exitCode -ne 0 -and $failed.stderr -match 'Example.java') 'compiler failures propagated'
    $null = Invoke-ProjectCommand @('tools','alpha','remove',$cache)
    $blocked = Invoke-AcceptanceShell -Write -Cwd android -Command $cmd
    Assert-Acceptance ($blocked.exitCode -ne 0 -and $blocked.stderr -match 'Gradle cache') 'cache revocation'
    $null = Invoke-ProjectCommand @('tools','alpha','restore',$cache)
    foreach ($dir in @("$cache\wrapper\dists","$cache\caches")) {
      $null = Invoke-ProjectCommand @('tools','alpha','add',$dir)
    }
    [IO.File]::WriteAllText($example,'public class Example { int x=pkg.Lib.value; }')
    Assert-ExitSuccess (Invoke-AcceptanceShell -Write -Cwd android -Timeout 90 -Command $cmd) 'restricted cache grants restore build'
    $null = Invoke-ProjectCommand @('tools','alpha','env','off')
  } finally { Stop-AcceptanceCore }
  Write-Host 'PASS offline Gradle Wrapper, generated dependency JAR, private lock and failed compile'
}

function Test-CommitIdentity {
  $format = 'format:%an|%ae|%cn|%ce'
  $local = Invoke-FixtureGit @('log','-1',"--pretty=$format")
  Assert-Acceptance ($local -ceq 'Acceptance|fixture@example.invalid|Acceptance|fixture@example.invalid') 'repository identity wins'

  $null = Invoke-FixtureGit @('config','--unset','user.name')
  $null = Invoke-FixtureGit @('config','--unset','user.email')
  $config = Join-Path $repo '.git\config'
  $before = (Get-FileHash -LiteralPath $config).Hash
  $created = Invoke-AcceptanceTool 'write_project_text_file' @{path='identity.txt';content='retry'}
  $status = Invoke-AcceptanceTool 'git_status'
  $staged = Invoke-AcceptanceTool 'git_stage' @{
    paths=@(@{path='identity.txt';expectedRevision=$created.revision})
    expectedHeadRevision=$status.headRevision
    expectedIndexRevision=$status.indexRevision
  }
  $request = @{project='alpha';message='Identity retry';expectedHeadRevision=$staged.headRevision;expectedIndexRevision=$staged.indexRevision}
  [IO.File]::WriteAllText($fixtureGitConfig,"[user]`nname = Partial Fixture`n")
  $index = Join-Path $repo '.git\index'
  $snapshot = (Get-FileHash -LiteralPath $index).Hash
  $denied = Call-ToolRaw 'git_commit' $request
  $errorText = $denied | ConvertTo-Json -Depth 10 -Compress
  Assert-Acceptance (($denied.Contains('error') -or $denied.result['isError']) -and
    $errorText.Contains('user.name') -and $errorText.Contains('user.email') -and
    !$errorText.Contains('Partial Fixture') -and !$errorText.Contains('invalid object ID')) 'missing Git identity diagnostic'
  $unchanged = Invoke-AcceptanceTool 'git_status'
  Assert-Acceptance ($unchanged.headRevision -ceq $staged.headRevision -and $unchanged.indexRevision -ceq $staged.indexRevision -and
    (Get-FileHash -LiteralPath $index).Hash -ceq $snapshot) 'missing identity preserves HEAD and index'

  [IO.File]::WriteAllText($fixtureGitConfig,"[user]`nname = Global Fixture`nemail = global@example.invalid`n[core]`nhooksPath = ignored`n")
  $shell = Invoke-AcceptanceShell @'
if ($env:GIT_CONFIG_GLOBAL -ne 'NUL' -or $env:GIT_AUTHOR_NAME -or $env:GIT_COMMITTER_EMAIL) { exit 1 }
git config --get user.email
if ($LASTEXITCODE -ne 1) { exit 2 }
exit 0
'@
  Assert-ExitSuccess $shell 'Shell does not inherit the host identity'
  $commit = Invoke-AcceptanceTool 'git_commit' $request
  $actual = Invoke-FixtureGit @('log','-1',"--pretty=$format")
  $reflog = Invoke-FixtureGit @('reflog','-1','--format=%gn|%ge')
  Assert-Acceptance ($commit.headRevision -cne $staged.headRevision -and
    $actual -ceq 'Global Fixture|global@example.invalid|Global Fixture|global@example.invalid' -and
    $reflog -ceq 'Global Fixture|global@example.invalid' -and
    (Get-FileHash -LiteralPath $config).Hash -ceq $before) 'global identity for commit and reflog without writing repository config'
  Write-Host 'PASS repository identity, missing identity rejection, global identity retry and Shell isolation'
}

function Test-Gateway {
  [IO.File]::WriteAllText($fixtureGitConfig,"[user]`nname = Other Fixture`nemail = other@example.invalid`n")
  Start-AcceptanceCore

  if ($Benchmark) { Measure-IsolatedCommands; return }
  $discover = Send-McpRequest 'server/discover' @{}
  Assert-Acceptance ($discover.result.supportedVersions -contains $script:ProtocolVersion) 'MCP discovery'
  $projects = Invoke-AcceptanceTool 'list_projects' @{} ''
  Assert-Acceptance ($projects.projects.Count -eq 2) 'project discovery'
  $rejected = Call-ToolRaw 'execute_project_shell' @{project='beta';command='Write-Output blocked'}
  Assert-Acceptance ($rejected.Contains('error') -or $rejected.result['isError']) 'files-only project'
  $caps = Invoke-AcceptanceTool 'get_project_capabilities'
  Assert-Acceptance ($caps.shell -and $caps.git) 'sandboxed execution advertised'
  Write-Host 'PASS discovery and files-only project'

  # Project registration only. The program directories themselves are never
  # modified. Even a cold context must reflect the effective Git policy.
  $gitRoots = @(foreach ($base in ($env:ProgramW6432,$env:ProgramFiles,${env:ProgramFiles(x86)} | Sort-Object -Unique)) {
    if ($base -and (Test-Path -LiteralPath (Join-Path $base 'Git\cmd\git.exe') -PathType Leaf)) { Join-Path $base 'Git' }
  })
  Assert-Acceptance ($gitRoots.Count -gt 0) 'Git for Windows installation'
  foreach ($root in $gitRoots) { $null = Invoke-ProjectCommand @('tools','alpha','block',$root) }
  $limited = Invoke-AcceptanceTool 'get_project_capabilities'
  Assert-Acceptance ($limited.gitAvailable -and !$limited.git -and $limited.shell) 'Git exclusion reflected before first command'
  $deniedGit = Call-ToolRaw 'git_status' @{project='alpha'}
  Assert-Acceptance ($deniedGit.Contains('error') -or $deniedGit.result['isError']) 'blocked controlled Git denied'
  Assert-ExitSuccess (Invoke-AcceptanceShell 'Write-Output still-available') 'Shell remains available without Git'
  foreach ($root in $gitRoots) { $null = Invoke-ProjectCommand @('tools','alpha','restore',$root) }
  Assert-Acceptance ((Invoke-AcceptanceTool 'get_project_capabilities').git) 'restored Git available'
  Write-Host 'PASS Git exclusion, metadata detection, controlled Git denial and restoration'

  $probe = Invoke-AcceptanceShell -Cwd '子目录' -Command @'
$ErrorActionPreference='Stop'
if ($env:FORGEMCP_PRIVATE_SENTINEL) { throw 'Unexpected host variable' }
if ((Get-Location).Path -ne [IO.Directory]::GetCurrentDirectory()) { throw 'Wrong native cwd' }
if ((Get-Content .\marker.txt) -ne 'inside') { throw 'Wrong relative cwd' }
Write-Output '运行正常'
cmd.exe /d /c echo child-ok
git --version
'@
  Assert-ExitSuccess $probe 'PowerShell'
  foreach ($expect in @('运行正常','child-ok','git version')) {
    Assert-Acceptance ($probe.stdout.Contains($expect)) "PATH/Unicode $expect"
  }
  $write = Invoke-AcceptanceShell -Write -Command '[IO.File]::WriteAllText("shell.txt", "written")'
  Assert-ExitSuccess $write 'write'
  Assert-Acceptance ([IO.File]::ReadAllText((Join-Path $repo 'shell.txt')) -eq 'written') 'actual worktree write'
  Assert-Acceptance ($write.changes.path -contains 'shell.txt') 'change report'
  $blocked = Invoke-AcceptanceShell '[IO.File]::WriteAllText("blocked.txt","x")'
  Assert-Acceptance (-not (Test-Path (Join-Path $repo 'blocked.txt'))) 'read-only mode blocked file creation'
  Assert-Acceptance ($blocked.exitCode -ne 0) "PowerShell failure signalled $($blocked | ConvertTo-Json -Compress -Depth 4)"
  Assert-Acceptance ((Invoke-AcceptanceShell 'cmd.exe /d /c exit 17').exitCode -eq 17) 'native process exit code'
  Assert-Acceptance ((Invoke-AcceptanceShell 'exit 23').exitCode -eq 23) 'explicit exit code'
  $head = [IO.File]::ReadAllText((Join-Path $repo '.git\HEAD'))
  $denied = Invoke-AcceptanceShell -Write -Command @'
$ErrorActionPreference = 'Stop'
$results = @()
try { [IO.File]::WriteAllText('.git\forge-blocked','x') } catch { $results+='git' }
try { [IO.File]::ReadAllText('..\project B\secret.txt') } catch { $results+='other-read' }
try { [IO.File]::WriteAllText('..\project B\blocked.txt','x') } catch { $results+='other-write' }
try { [IO.File]::ReadAllText('redirect\secret.txt') } catch { $results+='junction' }
if ($results.Count -ne 4) { throw "Denied operations $results" }
'@
  Assert-ExitSuccess $denied 'Git and cross-project boundaries'
  Assert-Acceptance ($head -eq [IO.File]::ReadAllText((Join-Path $repo '.git\HEAD'))) 'Git HEAD intact'
  Assert-Acceptance (-not (Test-Path (Join-Path $repo '.git\forge-blocked'))) 'Git metadata'
  Assert-Acceptance (-not (Test-Path (Join-Path $other 'blocked.txt'))) 'outside project'
  Write-Host 'PASS PowerShell, paths, child process, write tracking, read isolation and Git protection'

  Test-LoopbackBoundary

  $external = Join-Path $lab '临时 工具'
  $readAbsolute = @'
$ErrorActionPreference = 'Stop'
$target = [IO.Path]::GetFullPath('..\临时 工具\outside.txt')
try { [IO.File]::ReadAllText($target) } catch { 'denied' }
'@
  Assert-Acceptance ((Invoke-AcceptanceShell $readAbsolute).stdout.Trim() -eq 'denied') 'direct tool file access before grant'
  $null = Invoke-ProjectCommand @('tools','alpha','add',$external)
  Assert-Acceptance ((Invoke-AcceptanceShell $readAbsolute).stdout.Trim() -eq 'fixture-tool-data') 'direct tool file access during grant'
  $readonly = Invoke-AcceptanceShell -Write -Command @'
$target = [IO.Path]::GetFullPath('..\临时 工具\outside.txt')
try { [IO.File]::WriteAllText($target,'blocked') } catch { 'denied' }
'@
  Assert-Acceptance ($readonly.stdout.Trim() -eq 'denied' -and [IO.File]::ReadAllText((Join-Path $external 'outside.txt')) -eq 'fixture-tool-data') 'tool writes denied in write-enabled Shell'
  $null = Invoke-ProjectCommand @('tools','alpha','remove',$external)
  Assert-Acceptance ((Invoke-AcceptanceShell $readAbsolute).stdout.Trim() -eq 'denied') 'absolute access denied after grant revoked'
  Write-Host 'PASS tool directory read-only grant and live absolute-path revocation'

  foreach ($directory in @('artifacts','assets','scripts','tests')) {
    [void](New-Item -ItemType Directory -Path (Join-Path $repo $directory))
  }
  $probeLink = Join-Path $repo 'artifacts\external-link'
  [void](New-Item -ItemType HardLink -Path $probeLink -Target (Join-Path $other 'secret.txt'))
  try {
    $linked = Call-ToolRaw 'execute_project_shell' @{project='alpha';command='[IO.File]::ReadAllText("artifacts\external-link")'}
    $message = $linked | ConvertTo-Json -Depth 8 -Compress
    Assert-Acceptance (($linked.Contains('error') -or $linked.result['isError']) -and $message.Contains('hard link') -and -not $message.Contains('synthetic')) 'external hardlink read'
  } finally { [IO.File]::Delete($probeLink) }
  Write-Host 'PASS external hardlink protection'
  # The panel can verify a plain folder, then refresh detection after the
  # local user initializes a repository without removing project history.
  $null = Invoke-ProjectCommand @('shell','beta','enable')
  $plain = Invoke-AcceptanceTool 'get_project_capabilities' @{} 'beta'
  Assert-Acceptance ($plain.shell -and -not $plain.gitAvailable -and -not $plain.git) 'plain folder capability'
  $create = Invoke-AcceptanceTool 'execute_project_shell_write' @{
    command="[void][IO.Directory]::CreateDirectory('.git')"
  } 'beta'
  Assert-Acceptance ($create.exitCode -ne 0 -and -not (Test-Path -LiteralPath (Join-Path $other '.git'))) 'reserved Git directory'
  & git -C $other init -q -b main
  if ($LASTEXITCODE -ne 0) { throw 'Second fixture Git initialization failed.' }
  $null = Invoke-ProjectCommand @('shell','beta','enable')
  $refreshed = Invoke-AcceptanceTool 'get_project_capabilities' @{} 'beta'
  Assert-Acceptance ($refreshed.gitAvailable -and $refreshed.git) 'Git detection after registration'
  $null = Invoke-ProjectCommand @('shell','beta','disable')
  Write-Host 'PASS reserved .git name and Git detection after local re-verification'

  $created = Invoke-AcceptanceTool 'write_project_text_file' @{path='change.txt';content='checked'}
  $read = Invoke-AcceptanceTool 'read_project_text_file' @{path='change.txt'}
  Assert-Acceptance ($read.content -eq 'checked' -and $read.revision -eq $created.revision) 'edit and read'
  $status = Invoke-AcceptanceTool 'git_status'
  $entry = @($status.entries | Where-Object { $_.path -eq 'change.txt' })
  Assert-Acceptance ($entry.Count -eq 1 -and $entry[0].workTreeRevision -eq $read.revision) "Git worktree revision $($status | ConvertTo-Json -Depth 8 -Compress)"
  $paths = @(@{path='change.txt';expectedRevision=$entry[0].workTreeRevision})
  $staged = Invoke-AcceptanceTool 'git_stage' @{paths=$paths; expectedHeadRevision=$status.headRevision; expectedIndexRevision=$status.indexRevision}
  $observed = Invoke-AcceptanceTool 'git_status'
  Assert-Acceptance ($observed.indexRevision -ceq $staged.indexRevision -and $staged.indexRevision -cne $status.indexRevision -and
    $observed.headRevision -ceq $status.headRevision -and (Invoke-FixtureGit @('show',':change.txt')) -ceq 'checked') 'staged snapshot matches installed index'
  $unstaged = Invoke-AcceptanceTool 'git_unstage' @{paths=@('change.txt');expectedHeadRevision=$staged.headRevision;expectedIndexRevision=$staged.indexRevision}
  $observed = Invoke-AcceptanceTool 'git_status'
  Assert-Acceptance ($observed.indexRevision -ceq $status.indexRevision -and $unstaged.indexRevision -ceq $observed.indexRevision -and
    !(Test-Path -LiteralPath (Join-Path $repo '.git\index.lock'))) 'unstage restores original snapshot without a stale lock'
  Write-Host 'PASS long-path private Git tree, stage and unstage revision readback'
  $staged = Invoke-AcceptanceTool 'git_stage' @{paths=$paths;expectedHeadRevision=$unstaged.headRevision;expectedIndexRevision=$unstaged.indexRevision}
  $commit = Invoke-AcceptanceTool 'git_commit' @{message='MXC synthetic acceptance';expectedHeadRevision=$staged.headRevision;expectedIndexRevision=$staged.indexRevision}
  # The gateway returns opaque revision tokens scoped to this project.
  $after = Invoke-AcceptanceTool 'git_status'
  Assert-Acceptance ($commit.headRevision -eq $after.headRevision -and $commit.headRevision -ne $status.headRevision) 'committed revision'
  Assert-Acceptance ((Invoke-FixtureGit @('show','HEAD:change.txt')) -ceq 'checked') 'actual commit'
  Write-Host 'PASS MCP file edit and controlled Git status, stage, unstage, commit'
  Test-CommitIdentity

  if ($WithRust) {
    $build = Invoke-AcceptanceShell -Write -Command @'
$ErrorActionPreference = 'Stop'
if ($env:TEMP -ne $env:HOME -or $env:TMP -ne $env:HOME) { throw 'Unexpected scratch mapping' }
[IO.File]::WriteAllText([IO.Path]::Combine([IO.Path]::GetTempPath(),'tempcheck'),'ok')
cargo -V
rustc -V
cargo build --offline --quiet
'@ -Timeout 90
    Assert-ExitSuccess $build 'Cargo build'
    Assert-Acceptance (Test-Path (Join-Path $repo 'target\debug\forge-mxc-check.exe')) 'Cargo target in worktree'
    Assert-ExitSuccess (Invoke-AcceptanceShell -Command 'cargo build --offline --quiet' -Write -Timeout 90) 'incremental Cargo build with hard links'
    Write-Host 'PASS Rust toolchain and Cargo build to ProjectRoot\target'
  }
  $timed = Invoke-AcceptanceShell -Command 'Start-Sleep -Seconds 15' -Timeout 2
  Assert-Acceptance ($timed.timedOut -and $timed.terminationReason -eq 'timeout') 'bounded timeout'
  $task = Invoke-AcceptanceTool 'execute_project_shell_write' @{command='Start-Sleep -Seconds 4; Set-Content late.txt late'; executionMode='background'}
  Start-Sleep -Milliseconds 900
  $null = Invoke-AcceptanceTool 'cancel_project_task' @{taskId=$task.taskId}
  $final = Invoke-AcceptanceTool 'get_project_task_status' @{taskId=$task.taskId}
  Assert-Acceptance ($final.status -eq 'cancelled') 'task cancellation'
  $next = Invoke-AcceptanceShell 'Write-Output recovered'
  Assert-ExitSuccess $next 'recovery after cancel'
  Start-Sleep -Seconds 4
  Assert-Acceptance (-not (Test-Path (Join-Path $repo 'late.txt'))) 'cancelled process cannot write'
  if ($RepositoryCheck) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    foreach ($iteration in 1..2) {
      $watch.Restart()
      Assert-ExitSuccess (Invoke-AcceptanceShell 'Write-Output fixture-ok') 'small project Shell'
      Write-Host "PASS small project Shell $iteration $($watch.ElapsedMilliseconds) ms"
    }
    $watch.Restart()
    $null = Invoke-ProjectCommand @('add',$repositoryRoot,'--alias','source','--enable-shell')
    $registration = $watch.ElapsedMilliseconds
    foreach ($iteration in 1..2) {
      $watch.Restart()
      $attempt = Invoke-AcceptanceTool 'execute_project_shell' @{command='if (!(Test-Path -LiteralPath Cargo.toml)) {exit 2}; Write-Output source-ok'} 'source'
      Assert-ExitSuccess $attempt 'ForgeMCP repository Shell'
      Assert-Acceptance ($attempt.stdout.Trim() -ceq 'source-ok') 'source root selection'
      Write-Host "PASS repository registration $registration ms, Shell $iteration $($watch.ElapsedMilliseconds) ms"
    }
  }
  Write-Host 'PASS timeout and background cancellation'

  $overflow = Invoke-AcceptanceShell -Command '[Console]::Out.Write("x" * 1100000)'
  Assert-Acceptance ($overflow.outputLimitExceeded -and $overflow.truncated -and
    $overflow.terminationReason -eq 'output-limit' -and $overflow.stdout.Length -le 1MB) 'command output limit'
  $escaped = Invoke-AcceptanceShell -Command '[Console]::Out.Write([string]::new([char]0,550000))'
  Assert-Acceptance (-not $escaped.truncated -and $escaped.stdout.Length -eq 550000) 'escaped output frame'
  Assert-ExitSuccess (Invoke-AcceptanceShell -Command 'Write-Output ready') 'later commands remain usable'
  Write-Host 'PASS bounded output, JSON expansion and subsequent command'

  # Change only the disposable snapshot after successful verification. The
  # gateway should reject further commands and keep serving file requests.
  $helper = Join-Path $bin 'forgemcp-native-sandbox.exe'
  $resolved = (Resolve-Path -LiteralPath $helper).Path
  if ($resolved -ine [IO.Path]::GetFullPath($helper) -or
      [IO.Path]::GetDirectoryName($resolved) -ine $bin -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Unexpected helper path in temporary snapshot.'
  }
  $saved = Join-Path $bin 'held-helper.exe'
  Move-Item -LiteralPath $resolved -Destination $saved
  try {
    $reply = Call-ToolRaw 'execute_project_shell_write' @{project='alpha';command='Set-Content fallback.txt failed'}
    Assert-Acceptance ($reply.Contains('error') -or $reply.result['isError']) 'missing helper rejected'
    Assert-Acceptance (-not (Test-Path -LiteralPath (Join-Path $repo 'fallback.txt'))) 'no host execution'
    $available = Invoke-AcceptanceTool 'read_project_text_file' @{path='change.txt'}
    Assert-Acceptance ($available.content -ceq 'checked') 'file tools survive unavailable runtime'
  } finally {
    Move-Item -LiteralPath $saved -Destination $resolved
  }
  $null = Invoke-ProjectCommand @('shell','alpha','enable')
  Assert-ExitSuccess (Invoke-AcceptanceShell 'Write-Output restored') 'local re-verification'
  Write-Host 'PASS missing helper fails closed, files stay available and local recheck restores Shell'
}

[void](New-Item -ItemType Directory -Path $lab)
try {
  [void](New-Item -ItemType Directory -Path $bin)
  foreach ($file in @('forgemcp.exe','forgemcp-native-sandbox.exe')) {
    Copy-Item -LiteralPath (Join-Path $source $file) -Destination $bin
  }
  if ((& $controller --version) -notmatch '^ForgeMCP 4\.') { throw 'Build the v4 release binary first.' }
  & $controller doctor
  if ($LASTEXITCODE -ne 0) { throw 'MXC doctor failed' }
  if ($DoctorOnly) { return }

  [void](New-Item -ItemType Directory -Path $repo,$other)
  [void](New-Item -ItemType Directory -Path (Join-Path $repo '子目录'))
  [IO.File]::WriteAllText((Join-Path $repo '子目录\marker.txt'),'inside')
  [IO.File]::WriteAllText((Join-Path $other 'secret.txt'),'synthetic')
  $env:GIT_CONFIG_NOSYSTEM = '1'
  $env:GIT_CONFIG_GLOBAL = 'NUL'
  $null = Invoke-FixtureGit @('init','-q','-b','main')
  $null = Invoke-FixtureGit @('config','user.name','Acceptance')
  $null = Invoke-FixtureGit @('config','user.email','fixture@example.invalid')
  $null = Invoke-FixtureGit @('config','core.longpaths','false')
  $null = Invoke-FixtureGit @('commit','-q','--allow-empty','-m','fixture')
  $acl = (Get-Acl -LiteralPath $repo).Sddl
  $gitAcl = (Get-Acl -LiteralPath (Join-Path $repo '.git')).Sddl
  $redirect = Join-Path $repo 'redirect'
  [void](New-Item -ItemType Junction -Path $redirect -Target $other)
  $deniedRegistration = & $controller --data-root $data project add $redirect --alias redirected 2>&1
  Assert-Acceptance ($LASTEXITCODE -ne 0 -and ($deniedRegistration -join ' ') -match 'link') 'project junction rejected'
  Write-Host 'PASS redirect rejected before registering any project'
  $null = Invoke-ProjectCommand @('add',$repo,'--alias','alpha','--enable-shell')
  $null = Invoke-ProjectCommand @('add',$other,'--alias','beta')
  if ($CustomScriptModes) {
    Test-CustomScriptModes
    return
  }
  if ($MultiEnvironment) {
    Test-MultiEnvironment
    return
  }
  if ($ProjectBindings) {
    Test-ProjectBindings
    return
  }
  if ($PanelScratch) {
    Test-PanelScratch
    return
  }
  if ($PythonFixture) {
    Test-OfflinePython
    return
  }
  if ($RustFixture) {
    Test-OfflineRust
    return
  }
  if ($GoSdk) {
    Test-OfflineGo
    return
  }
  if ($ViteFixture) {
    Test-OfflineVite
    return
  }
  if ($GradleDistribution -or $JbrSdk -or $AndroidSdk -or $AndroidMaven) {
    if (!$GradleDistribution -or !$JbrSdk) { throw 'Provide both -GradleDistribution and -JbrSdk.' }
    if ([bool]$AndroidSdk -ne [bool]$AndroidMaven) { throw 'Provide both -AndroidSdk and -AndroidMaven.' }
    Test-ToolEnvironment
    Test-OfflineWrapper
    return
  }
  if ($WithRust) {
    $rust = (& rustc --print sysroot).Trim()
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath (Join-Path $rust 'bin\rustc.exe'))) { throw 'A local Rust toolchain is required for -WithRust.' }
    $null = Invoke-ProjectCommand @('tools','alpha','add',$rust)
    [IO.File]::WriteAllText((Join-Path $repo 'Cargo.toml'), @'
[package]
name = "forge-mxc-check"
version = "0.1.0"
edition = "2024"
'@)
    [void](New-Item -ItemType Directory -Path (Join-Path $repo 'src'))
    [IO.File]::WriteAllText((Join-Path $repo 'src\main.rs'),'fn main() { println!("forge-mxc-ok"); }')
  }
  $projects = Invoke-ProjectCommand @('list','--json') | ConvertFrom-Json
  Assert-Acceptance ($projects.Count -eq 2 -and $projects[0].shellState -eq 'ready') 'registry'
  if (-not $Benchmark) {
    Test-ToolEnvironment
    Test-BuildProfiles
    Test-ProjectToolGrants
  }
  try { Test-Gateway } finally { Stop-AcceptanceCore }
  if ($Benchmark) { return }
  $registered = @('alpha','beta')
  if ($RepositoryCheck) { $registered += 'source' }
  foreach ($alias in $registered) {
    $null = Invoke-ProjectCommand @('shell',$alias,'disable')
    $null = Invoke-ProjectCommand @('remove',$alias,'--confirm')
  }
  Assert-Acceptance ((Get-Acl -LiteralPath $repo).Sddl -ceq $acl) 'worktree ACL unchanged'
  Assert-Acceptance ((Get-Acl -LiteralPath (Join-Path $repo '.git')).Sddl -ceq $gitAcl) 'Git ACL unchanged'
  Assert-Acceptance ([IO.File]::ReadAllText((Join-Path $repo 'change.txt')) -eq 'checked') 'registration removal preserves project'
  Write-Host 'PASS normal-user lifecycle with no ACL changes'
} finally {
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $name -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Refusing to clean an unexpected acceptance directory.'
  }
  $junction = Join-Path $repo 'redirect'
  if (Test-Path -LiteralPath $junction) { [IO.Directory]::Delete($junction) }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

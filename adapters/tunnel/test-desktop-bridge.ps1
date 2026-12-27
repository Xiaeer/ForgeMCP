#Requires -Version 7.0
# Standalone v4 acceptance. No installed state, credential, broker or hosted service.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$TunnelClient)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'The desktop bridge requires Windows.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Run this test as a normal user.'
}
$source = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$release = Join-Path $source 'target\release'
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-bridge-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $name
$local = Join-Path $lab 'local'
$bin = Join-Path $local 'ForgeMCP-v4\core'
$data = Join-Path $local 'ForgeMCP-v4\projects'
$exe = Join-Path $bin 'forgemcp.exe'
$gateway = Join-Path $bin 'invoke-active-forgemcp.ps1'
$bridge = Join-Path $PSScriptRoot 'invoke-core.ps1'
$pwsh = Join-Path $PSHOME 'pwsh.exe'
$client = Get-Item -LiteralPath $TunnelClient -Force
if ($client.Extension -ine '.exe' -or $client.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
  throw 'Select an official tunnel-client executable.'
}
$urlFile = Join-Path $lab 'urls.json'
$project = Join-Path $lab '项目 A'
$second = Join-Path $lab 'B'
$script:RequestId = 0
$script:ProtocolVersion = '2026-07-28'
$script:Proxy = $null
$script:Endpoint = $null
$script:Utf8 = [Text.UTF8Encoding]::new($false)

function Invoke-FixtureProject([string[]]$Arguments) {
  $result = & $exe --data-root $data project @Arguments
  if ($LASTEXITCODE -ne 0) { throw "Project command failed ($Arguments)" }
  return $result
}

function New-PrivateProcess([string]$FileName, [string[]]$Arguments) {
  $info = [Diagnostics.ProcessStartInfo]::new($FileName)
  foreach ($value in $Arguments) { $info.ArgumentList.Add($value) }
  $info.UseShellExecute = $false
  $info.CreateNoWindow = $true
  $info.WorkingDirectory = $lab
  $info.RedirectStandardInput = $true
  $info.RedirectStandardOutput = $true
  $info.RedirectStandardError = $true
  $info.StandardInputEncoding = $script:Utf8
  $info.StandardOutputEncoding = $script:Utf8
  $info.StandardErrorEncoding = $script:Utf8
  foreach ($key in @($info.Environment.Keys)) {
    if ($key -match '^(CONTROL_PLANE_|OPENAI_|TUNNEL_|MCP_|CLOUDFLARED_|FORGEMCP_|HTTPS?_PROXY|ALL_PROXY)') {
      [void]$info.Environment.Remove($key)
    }
  }
  $info.Environment['LOCALAPPDATA'] = $local
  $info.Environment['CONTROL_PLANE_API_KEY'] = 'local-test-marker'
  $info.Environment['OPENAI_API_KEY'] = 'local-test-marker'
  if ($FileName -eq $pwsh) {
    # The bridge must recognize Windows even with a minimal environment.
    [void]$info.Environment.Remove('OS')
    $info.Environment['CLOUDFLARED_TUNNEL_TOKEN'] = 'local-test-marker'
    $info.Environment['HTTPS_PROXY'] = 'http://127.0.0.1:1'
  }
  return [Diagnostics.Process]::Start($info)
}

function Stop-FixtureProcess([Diagnostics.Process]$Process) {
  if ($null -eq $Process) { return }
  try {
    if (-not $Process.HasExited) { $Process.Kill($true) }
    if (-not $Process.WaitForExit(10000)) { throw 'Local bridge process did not close.' }
  } finally { $Process.Dispose() }
}

function Test-BridgeEnvironment {
  $fixture = Join-Path $lab 'check-environment.ps1'
  [IO.File]::WriteAllText($fixture,@'
param([switch]$Gateway,[string]$MaxAccess)
if (-not $Gateway -or $MaxAccess -ne 'sandboxed-exec') { exit 7 }
if ($env:CONTROL_PLANE_API_KEY -or $env:OPENAI_API_KEY -or $env:HTTPS_PROXY -or $env:CLOUDFLARED_TUNNEL_TOKEN) { exit 8 }
Write-Output 'clean'
'@)
  $test = New-PrivateProcess $pwsh @('-NoProfile','-NonInteractive','-File',$bridge,'-CoreCommand',$fixture)
  try {
    if (-not $test.WaitForExit(10000) -or $test.ExitCode -ne 0 -or $test.StandardOutput.ReadToEnd().Trim() -cne 'clean') {
      throw 'The command bridge did not isolate its transport environment.'
    }
    Write-Host 'PASS transport variables removed before invoking the Core command'
  } finally { Stop-FixtureProcess $test }
}

function Test-Session {
  $process = New-PrivateProcess $pwsh @('-NoProfile','-NonInteractive','-File',$bridge,'-CoreCommand',$gateway)
  $stderr = $process.StandardError.ReadToEndAsync()
  try {
    $messages = @(
      @{id=1;method='initialize';params=@{protocolVersion='2025-11-25';capabilities=@{};clientInfo=@{name='fixture';version='1'}}},
      @{method='notifications/initialized'},
      @{id=2;method='tools/list';params=@{}},
      @{id=3;method='tools/call';params=@{name='list_projects';arguments=@{}}}
    )
    foreach ($message in $messages) {
      $message.jsonrpc = '2.0'
      $process.StandardInput.WriteLine(($message | ConvertTo-Json -Depth 10 -Compress))
      $process.StandardInput.Flush()
      if (-not $message.Contains('id')) { continue }
      $line = $process.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(20)).GetAwaiter().GetResult()
      if (-not $line) { throw 'The local bridge closed before replying.' }
      $reply = $line | ConvertFrom-Json -AsHashtable -Depth 60
      if ($reply.id -ne $message.id -or $reply.Contains('error')) { throw "Invalid reply to $($message.method)" }
      switch ($message.id) {
        1 { if ($reply.result.protocolVersion -ne '2025-11-25') { throw 'Session negotiation failed.' } }
        2 {
          if ('list_projects' -notin $reply.result.tools.name) { throw 'Project selector missing from the first page.' }
        }
        3 { if ($reply.result.structuredContent.projects[0].project -cne 'alpha') { throw 'Wrong project registry.' } }
      }
    }
    $process.StandardInput.Close()
    if (-not $process.WaitForExit(10000) -or $process.ExitCode -ne 0) { throw 'Bridge shutdown failed.' }
    Write-Host 'PASS stdio session and desktop manifest'
  } finally { Stop-FixtureProcess $process }
}

function Start-LocalProxy {
  $command = ('"{0}" -NoLogo -NoProfile -NonInteractive -File "{1}" -CoreCommand "{2}"' -f $pwsh,$bridge,$gateway).Replace('\','/')
  $script:Proxy = New-PrivateProcess $client.FullName @(
    'dev','proxy','--listen','127.0.0.1:0','--duration','180s','--readiness-timeout','20s',
    '--mcp-command',$command,'--url-file',$urlFile
  )
  $script:Output = $script:Proxy.StandardOutput.ReadToEndAsync()
  $script:Errors = $script:Proxy.StandardError.ReadToEndAsync()
  $limit = [DateTime]::UtcNow.AddSeconds(25)
  while (-not (Test-Path -LiteralPath $urlFile -PathType Leaf)) {
    if ($script:Proxy.HasExited) { throw 'Local proxy closed before readiness.' }
    if ([DateTime]::UtcNow -gt $limit) { throw 'Local proxy startup timed out.' }
    Start-Sleep -Milliseconds 100
  }
  $script:Endpoint = [Uri](Get-Content -LiteralPath $urlFile -Raw | ConvertFrom-Json).mcp_url
  if ($script:Endpoint.Host -cne '127.0.0.1' -or $script:Endpoint.Scheme -cne 'http') { throw 'Expected loopback proxy.' }
}

function Invoke-LocalRequest([string]$Method, [hashtable]$Params) {
  $script:RequestId++
  $Params._meta = @{
    'io.modelcontextprotocol/protocolVersion'=$script:ProtocolVersion
    'io.modelcontextprotocol/clientCapabilities'=@{}
    'io.modelcontextprotocol/clientInfo'=@{name='desktop-bridge-test';version='1'}
  }
  $body = @{jsonrpc='2.0';id=$script:RequestId;method=$Method;params=$Params} | ConvertTo-Json -Depth 16 -Compress
  $options = @{
    Uri=$script:Endpoint
    Method='POST'
    Headers=@{ 'MCP-Protocol-Version'=$script:ProtocolVersion }
    Body=$script:Utf8.GetBytes($body)
    ContentType='application/json'
    TimeoutSec=40
    MaximumRedirection=0
    NoProxy=$true
  }
  $response = (Invoke-WebRequest @options).Content | ConvertFrom-Json -Depth 80 -AsHashtable
  if ($response.id -ne $script:RequestId -or $response.Contains('error')) { throw "Bad proxy reply to $Method" }
  return $response.result
}

function Invoke-LocalTool([string]$Name, [hashtable]$Arguments, [switch]$ExpectFailure) {
  $result = Invoke-LocalRequest 'tools/call' @{name=$Name;arguments=$Arguments}
  $failed = $result.Contains('isError') -and $result.isError
  if ($failed -ne $ExpectFailure.IsPresent) { throw "Unexpected $Name response $($result.content[0].text)" }
  if (-not $ExpectFailure) { return $result.structuredContent }
}

try {
  [void][IO.Directory]::CreateDirectory($bin)
  $digests = foreach ($file in @('forgemcp.exe','forgemcp-native-sandbox.exe')) {
    Copy-Item -LiteralPath (Join-Path $release $file) -Destination $bin
    (Get-FileHash -LiteralPath (Join-Path $bin $file)).Hash
  }
  [IO.File]::WriteAllLines((Join-Path $bin 'core.sha256'),[string[]]$digests)
  Copy-Item -LiteralPath (Join-Path $source 'scripts\windows\desktop-core.ps1') -Destination $gateway
  if ((& $exe --version) -notmatch '^ForgeMCP 4\.') { throw 'Build the v4 release binary first.' }
  [void][IO.Directory]::CreateDirectory($project)
  [void][IO.Directory]::CreateDirectory($second)
  [IO.File]::WriteAllText((Join-Path $project 'hello.txt'),'桥接成功')
  $acl = (Get-Acl -LiteralPath $project).Sddl
  $null = Invoke-FixtureProject @('add',$project,'--alias','alpha','--enable-shell')
  $null = Invoke-FixtureProject @('access','alpha','gateway','sandboxed-exec')
  Test-BridgeEnvironment
  Test-Session
  Start-LocalProxy
  $discover = Invoke-LocalRequest 'server/discover' @{}
  if ($script:ProtocolVersion -notin $discover.supportedVersions) { throw 'MCP discovery failed.' }
  $names = @()
  $page = @{}
  do {
    $catalog = Invoke-LocalRequest 'tools/list' $page
    $names += $catalog.tools.name
    if (-not $catalog.Contains('nextCursor') -or -not $catalog.nextCursor) { break }
    $page = @{cursor=$catalog.nextCursor}
  } while ($true)
  foreach ($tool in @('list_projects','read_project_text_file','write_project_text_file',
      'execute_project_shell','execute_project_shell_write','git_status','git_commit')) {
    if ($tool -notin $names) { throw "Missing tool $tool" }
  }
  $file = Invoke-LocalTool 'read_project_text_file' @{project='alpha';path='hello.txt'}
  if ($file.content -cne '桥接成功') { throw 'Unicode read failed.' }
  $null = Invoke-LocalTool 'write_project_text_file' @{project='alpha';path='answer.txt';content='42'}
  $check = Invoke-LocalTool 'execute_project_shell' @{
    project='alpha'
    command='if ($env:CONTROL_PLANE_API_KEY -or $env:OPENAI_API_KEY -or $env:MCP_COMMAND) { exit 7 }; Get-Content answer.txt'
  }
  if ($check.exitCode -ne 0 -or $check.stdout.Trim() -cne '42') { throw 'MXC read or transport isolation failed.' }
  $write = Invoke-LocalTool 'execute_project_shell_write' @{
    project='alpha';command='Set-Content done.txt finished'
  }
  if ($write.exitCode -ne 0 -or [IO.File]::ReadAllText((Join-Path $project 'done.txt')).Trim() -ne 'finished') {
    throw 'MXC write failed.'
  }
  Write-Host "PASS official local proxy, $($names.Count) tools, Unicode, file editing and isolated PowerShell"
  $null = Invoke-FixtureProject @('add',$second,'--alias','beta')
  $limited = Invoke-LocalTool 'list_projects' @{}
  if ($limited.projects.Count -ne 1) { throw 'New local project leaked to the tunnel.' }
  Invoke-LocalTool 'get_project_capabilities' @{project='beta'} -ExpectFailure
  $null = Invoke-FixtureProject @('access','beta','gateway','sandboxed-exec')
  $projects = Invoke-LocalTool 'list_projects' @{}
  if ($projects.projects.Count -ne 2) { throw 'Hot registration failed.' }
  $shell = @{project='beta';command='Write-Output online'}
  Invoke-LocalTool 'execute_project_shell' $shell -ExpectFailure
  $null = Invoke-FixtureProject @('shell','beta','enable')
  $enabled = Invoke-LocalTool 'execute_project_shell' $shell
  if ($enabled.exitCode -ne 0 -or $enabled.stdout.Trim() -cne 'online') { throw 'Activation failed.' }
  $task = Invoke-LocalTool 'execute_project_shell' @{
    project='beta';command='Start-Sleep -Seconds 20';executionMode='background'
  }
  $denied = & $exe --data-root $data project shell beta disable 2>&1
  if ($LASTEXITCODE -eq 0 -or ($denied -join ' ') -notmatch 'active in a ForgeMCP Core') {
    throw 'An active job must retain the project lease.'
  }
  $null = Invoke-LocalTool 'cancel_project_task' @{project='beta';taskId=$task.taskId}
  $status = Invoke-LocalTool 'get_project_task_status' @{project='beta';taskId=$task.taskId}
  if ($status.status -cne 'cancelled') { throw 'Background cancellation failed.' }
  $null = Invoke-FixtureProject @('shell','beta','disable')
  Invoke-LocalTool 'execute_project_shell' $shell -ExpectFailure
  $null = Invoke-FixtureProject @('shell','alpha','disable')
  foreach ($alias in @('alpha','beta')) { $null = Invoke-FixtureProject @('remove',$alias,'--confirm') }
  $after = Invoke-LocalTool 'list_projects' @{}
  if ($after.projects.Count -ne 0) { throw 'Removed projects still exposed.' }
  Stop-FixtureProcess $script:Proxy
  $script:Proxy = $null
  if ((Get-Acl -LiteralPath $project).Sddl -cne $acl) { throw 'Original ACL changed.' }
  Write-Host 'PASS live enable, revocation, removal and project ACL'
} finally {
  Stop-FixtureProcess $script:Proxy
  if (Test-Path -LiteralPath $lab) {
    $resolved = (Resolve-Path -LiteralPath $lab).Path
    if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $name -or
        (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
      throw 'Unexpected test directory. Refusing cleanup.'
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
  }
}

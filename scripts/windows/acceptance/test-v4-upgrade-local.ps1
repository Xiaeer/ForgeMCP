#Requires -Version 7.0
# Use a trusted, locally built 4.0 setup from before client permissions.
# No GUI, installed state, real credentials or hosted operation is used.
[CmdletBinding()]
param(
  [Parameter(Mandatory)][string]$PreviousSetup,
  [string]$TestClient
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or ([Security.Principal.WindowsPrincipal]::new(
    [Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Run as a normal Windows user.'
}
$utf8 = [Text.UTF8Encoding]::new($false)
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-upgrade-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $name
$local = Join-Path $lab '模拟用户'
$programs = Join-Path $lab 'shortcuts'
$project = Join-Path $lab '旧项目 A'
$tools = Join-Path $lab '开发工具'
$setup = Join-Path $PSScriptRoot '..\..\..\target\desktop\ForgeMCP-Setup.exe'

function Assert-Upgrade([bool]$Ok,[string]$Label) {
  if (!$Ok) { throw "Failed upgrade check $Label" }
}

function New-TestInstallation([string]$Package) {
  # LoadFile preserves each package's own path and resources, even with
  # identical assembly names. Invoke only the installer with synthetic roots.
  $source = (Resolve-Path -LiteralPath $Package).Path
  $assembly = [Reflection.Assembly]::LoadFile($source)
  $type = $assembly.GetType('ForgeDesktop.Installation',$true)
  $instance = $type.GetConstructors()[0].Invoke([object[]]@(
    $local.PSObject.BaseObject,$programs.PSObject.BaseObject,$null))
  Assert-Upgrade ($instance.Home -ieq (Join-Path $local 'ForgeMCP-v4') -and
    $instance.AdapterHome -ieq (Join-Path $local 'ForgeMCP-TunnelAdapter-v4') -and
    $instance.Current -ieq $source) 'isolated installation root and assembly'
  return $instance
}

function Invoke-Registration([string[]]$Arguments) {
  $out = & $core --data-root $data project @Arguments
  if ($LASTEXITCODE) { throw "Management command failed: $($Arguments[0])" }
  return $out
}

function Invoke-UpgradeTool([string]$Tool,[hashtable]$Parameters,[string]$Client = '') {
  $psi = [Diagnostics.ProcessStartInfo]::new($core)
  foreach ($arg in @('serve','--data-root',$data,'--max-access','sandboxed-exec')) { $psi.ArgumentList.Add($arg) }
  if ($Client) { $psi.ArgumentList.Add('--client'); $psi.ArgumentList.Add($Client) }
  $psi.WorkingDirectory = Split-Path -Parent $core
  $psi.UseShellExecute = $false
  $psi.CreateNoWindow = $true
  $psi.RedirectStandardInput = $psi.RedirectStandardOutput = $psi.RedirectStandardError = $true
  $psi.StandardInputEncoding = $psi.StandardOutputEncoding = $psi.StandardErrorEncoding = $utf8
  $p = [Diagnostics.Process]::Start($psi)
  try {
    $errorText = $p.StandardError.ReadToEndAsync()
    $rpc = @{jsonrpc='2.0';id=1;method='tools/call';params=@{
      name=$Tool;arguments=$Parameters;_meta=@{
        'io.modelcontextprotocol/protocolVersion'='2026-07-28'
        'io.modelcontextprotocol/clientCapabilities'=@{}
        'io.modelcontextprotocol/clientInfo'=@{name='forge-upgrade';version='1.0'}
      }
    }}
    $p.StandardInput.WriteLine(($rpc | ConvertTo-Json -Depth 12 -Compress))
    $p.StandardInput.Flush()
    $line = $p.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(60)).GetAwaiter().GetResult()
    $p.StandardInput.Close()
    Assert-Upgrade ($p.WaitForExit(10000) -and $p.ExitCode -eq 0 -and $line) "MCP lifecycle $Tool"
    $null = $errorText.GetAwaiter().GetResult()
    $reply = $line | ConvertFrom-Json -Depth 32 -AsHashtable
    Assert-Upgrade ($reply.id -eq 1 -and !$reply['error'] -and !$reply.result['isError']) "MCP call $Tool"
    return $reply.result.structuredContent
  } finally {
    if (!$p.HasExited) { $p.Kill($true); $p.WaitForExit() }
    $p.Dispose()
  }
}

function Invoke-TestLauncher($Install,[switch]$Create) {
  # Restrict this temporary adapter to the fixture's LocalApplicationData.
  $path = $Install.Adapter
  $originalBytes = [IO.File]::ReadAllBytes($path)
  $source = [IO.File]::ReadAllText($path)
  $lookup = '[Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)'
  Assert-Upgrade ($source.Split($lookup,[StringSplitOptions]::None).Count -eq 5) 'launcher state boundary'
  $root = '[IO.Path]::GetFullPath((Join-Path $PSScriptRoot ''..\..''))'
  try {
    [IO.File]::WriteAllText($path,$source.Replace($lookup,$root),$utf8)
    if ($Create) {
      $id = 'tunnel_' + ('0' * 32)
      $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $path -ConfigureConnection -TunnelClientPath $TestClient -TunnelId $id -ReadKeyFromStdin
      Assert-Upgrade ($LASTEXITCODE -eq 0) 'old profile and synthetic credential'
    } else {
      $status = & pwsh -NoProfile -NonInteractive -File $path -ClientStatus
      Assert-Upgrade ($LASTEXITCODE -eq 0 -and ($status | ConvertFrom-Json).localOnly) 'offline client inspection'
    }
  } finally { [IO.File]::WriteAllBytes($path,$originalBytes) }
}

function Get-ConnectionHashes($Install) {
  $root = Split-Path -Parent $Install.Config
  $files = @($Install.Config,(Join-Path $root 'control-plane-api-key.dpapi'),(Join-Path $root 'client\tunnel-client.exe'))
  $files += @(Get-ChildItem -LiteralPath (Join-Path $root 'profiles') -File | Sort-Object Name | ForEach-Object FullName)
  Assert-Upgrade ($files.Count -ge 4) 'existing connection assets'
  return (@(foreach ($file in $files) { (Get-FileHash -LiteralPath $file).Hash }) -join ',')
}

if ($TestClient) {
  $TestClient = (Resolve-Path -LiteralPath $TestClient).Path
  $policy = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot '..\..\..\adapters\tunnel\client-compatibility.json') | ConvertFrom-Json
  Assert-Upgrade ((Get-FileHash -LiteralPath $TestClient).Hash -ieq $policy.baseline.clientSha256) 'pinned official offline client'
}
$old = New-TestInstallation $PreviousSetup
$new = New-TestInstallation $setup
Assert-Upgrade ($old.GetType().GetMethod('Install').GetParameters().Count -eq 1 -and
    $new.GetType().GetMethod('Install').GetParameters().Count -eq 2) 'previous and current setup'
$core = $old.Core
$data = $old.Data
$registry = Join-Path $data 'registry.json'
$marker = Join-Path $project 'marker.txt'
try {
  foreach ($path in $programs,$project,$tools) { [void][IO.Directory]::CreateDirectory($path) }
  $old.Install($false)
  $old.InstallAdapter()
  $old.CheckPackage($true)
  if ($TestClient) {
    Invoke-TestLauncher $old -Create
    $connectionBefore = Get-ConnectionHashes $old
  }
  $null = Invoke-Registration @('add',$project,'--alias','legacy','--enable-shell')
  $null = Invoke-Registration @('tools','legacy','add',$tools)
  $before = Get-Content -Raw -LiteralPath $registry | ConvertFrom-Json -AsHashtable
  Assert-Upgrade (!$before.projects[0].Contains('clientAccess') -and !$before.projects[0].Contains('autoUserTools')) 'legacy registry fields'
  $change = Invoke-UpgradeTool 'write_project_text_file' @{project='legacy';path='marker.txt';content='from previous version'}
  Assert-Upgrade ($change.changeId -and [IO.File]::ReadAllText($marker) -ceq 'from previous version') 'old version file history'
  $original = (Get-FileHash -LiteralPath $registry).Hash
  $panelHash = (Get-FileHash -LiteralPath $old.Panel).Hash
  $oldCore = Join-Path $lab 'previous-core.exe'
  [IO.File]::Copy($core,$oldCore)

  # Force a post-activation failure with an unrelated shortcut in the lab.
  $link = Join-Path $programs 'ForgeMCP 4.lnk'
  $shell = New-Object -ComObject WScript.Shell
  $shortcut = $shell.CreateShortcut($link)
  $shortcut.TargetPath = $core
  $shortcut.Save()
  $conflict = (Get-FileHash -LiteralPath $link).Hash
  $failed = $false
  try { $new.Install($true,$null) } catch { $failed = $_.Exception.GetBaseException().Message.Contains('同名快捷方式') }
  Assert-Upgrade ($failed -and (Get-FileHash -LiteralPath $link).Hash -ceq $conflict -and
      $panelHash -ceq (Get-FileHash -LiteralPath $old.Panel).Hash -and !(Test-Path -LiteralPath $new.Remote)) 'rollback to old installation'
  $old.CheckPackage($false)
  $read = Invoke-UpgradeTool 'read_project_text_file' @{project='legacy';path='marker.txt'}
  Assert-Upgrade ($read.content -ceq 'from previous version' -and (Get-FileHash -LiteralPath $registry).Hash -ceq $original) 'old runtime usable after rollback'
  Write-Host 'PASS previous installer, isolated project, genuine post-activation failure and full rollback'

  $new.Install($false,$null)
  $new.CheckPackage($false)
  $new.CheckRemote()
  $new.InstallAdapter()
  $new.CheckPackage($true)
  Assert-Upgrade ((Get-FileHash -LiteralPath $registry).Hash -ceq $original) 'installer preserves project registry bytes'
  $updated = @(Invoke-Registration @('list','--json') | ConvertFrom-Json)
  Assert-Upgrade ($updated.Count -eq 1 -and $updated[0].projectId -eq $before.projects[0].projectId -and
    $updated[0].toolRoots.Count -eq 1 -and !$updated[0].autoUserTools -and $updated[0].shellState -eq 'ready') 'preserved project and tool permissions'
  foreach ($id in 'local','gateway','gemini') {
    $visible = Invoke-UpgradeTool 'list_projects' @{} $id
    Assert-Upgrade ($visible.projects.Count -eq [int]($id -ne 'gemini')) "legacy visibility $id"
  }
  $command = Invoke-UpgradeTool 'execute_project_shell' @{project='legacy';command="Write-Output 'upgraded-mxc'"} 'gateway'
  Assert-Upgrade ($command.exitCode -eq 0 -and $command.stdout.Trim() -ceq 'upgraded-mxc') 'previous shell authorization'
  $null = & $oldCore --data-root $data project list --json
  Assert-Upgrade ($LASTEXITCODE -eq 0 -and (Get-FileHash -LiteralPath $registry).Hash -ceq $original) 'read-only use preserves legacy registry'
  $null = Invoke-Registration @('access','legacy','gemini','read-only')
  $migrated = (Get-FileHash -LiteralPath $registry).Hash
  $null = & $oldCore --data-root $data project list --json 2>&1
  Assert-Upgrade ($LASTEXITCODE -ne 0 -and $migrated -cne $original -and
      (Get-FileHash -LiteralPath $registry).Hash -ceq $migrated) 'old Core must not silently ignore the new permissions'
  Write-Host 'PASS old Core reads original registry but rejects new permission fields without rewriting them'
  $caps = Invoke-UpgradeTool 'get_project_capabilities' @{project='legacy'} 'gemini'
  Assert-Upgrade ($caps.maxAccess -eq 'read-only' -and !$caps.shell -and !$caps.edit) 'explicit opt-in required for a new profile'
  $null = Invoke-UpgradeTool 'rollback_project_change' @{project='legacy';changeId=$change.changeId}
  Assert-Upgrade (!(Test-Path -LiteralPath $marker)) 'history from previous version can be rolled back'
  Write-Host 'PASS clean upgrade, preserved identity, tool roots, real MXC, original grants, new client opt-in and old history rollback'
  if ($TestClient) {
    Invoke-TestLauncher $new
    Assert-Upgrade ($connectionBefore -ceq (Get-ConnectionHashes $new)) 'configuration, profile, client and DPAPI unchanged'
    Write-Host 'PASS old adapter runtime replacement, configuration, official client, existing profile and encrypted credential'
  }
} finally {
  if (Test-Path -LiteralPath $lab) {
    $resolved = (Resolve-Path -LiteralPath $lab).Path
    if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $name -or
        (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw 'Unexpected fixture path' }
    Remove-Item -LiteralPath $resolved -Recurse -Force
  }
}

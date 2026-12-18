#Requires -Version 7.0

[CmdletBinding()]
param(
  [string]$SourceRoot = (Join-Path $PSScriptRoot "..\.."),
  [ValidatePattern('^[a-f0-9]{40}$')]
  [string]$ExpectedCommit = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") { throw "ForgeMCP tunnel adapter publishing is Windows-only." }

$script:SystemSid = "S-1-5-18"
$script:AdapterFiles = @(
  "invoke-core.ps1"
  "start-forgemcp-tunnel.ps1"
  "client-updates.ps1"
  "client-compatibility.json"
)

function Get-CurrentSid {
  return [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
}

function Assert-NoReparseChain([string]$Value, [string]$Label) {
  $fullPath = [IO.Path]::GetFullPath($Value)
  $root = [IO.Path]::GetPathRoot($fullPath)
  if (-not $root) { throw "$Label is not an absolute filesystem path." }
  $relative = $fullPath.Substring($root.Length)
  $current = $root
  foreach ($segment in @($relative -split '[\\/]+')) {
    if (-not $segment) { continue }
    $current = Join-Path $current $segment
    if (-not (Test-Path -LiteralPath $current)) { break }
    $item = Get-Item -LiteralPath $current -Force
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
      throw "$Label must not contain a link, junction, or reparse point."
    }
  }
}

function Set-PrivateAcl([string]$Value) {
  Assert-NoReparseChain $Value "Tunnel adapter path"
  $item = Get-Item -LiteralPath $Value -Force -ErrorAction Stop
  if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { throw "Tunnel adapter path must not be a link." }
  $account = [Security.Principal.WindowsIdentity]::GetCurrent().Name
  $grant = if ($item.PSIsContainer) { @("${account}:(OI)(CI)F", "*$($script:SystemSid):(OI)(CI)F") } else { @("${account}:F", "*$($script:SystemSid):F") }
  & icacls.exe $item.FullName /inheritance:r /grant:r @grant /Q | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "Could not secure the ForgeMCP tunnel adapter path." }
  & icacls.exe $item.FullName /setowner $account /Q | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "Could not assign the ForgeMCP tunnel adapter owner." }
}

function Assert-PowerShellParses([string]$Path) {
  $tokens = $null
  $errors = $null
  [Management.Automation.Language.Parser]::ParseFile($Path, [ref]$tokens, [ref]$errors) | Out-Null
  if ($errors.Count -ne 0) {
    $summary = @($errors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join "; "
    throw "Tunnel adapter PowerShell parser validation failed for $(Split-Path $Path -Leaf): $summary"
  }
}

$source = [IO.Path]::GetFullPath($SourceRoot).TrimEnd('\', '/')
$adapterSource = Join-Path $source "adapters\tunnel"
Assert-NoReparseChain $source "ForgeMCP source root"
Assert-NoReparseChain $adapterSource "Tunnel adapter source"
if (-not (Test-Path -LiteralPath $adapterSource -PathType Container)) { throw "Tunnel adapter source directory was not found." }

if ($ExpectedCommit) {
  $safeRoot = $source.Replace('\', '/')
  $head = @(& git -c "safe.directory=$safeRoot" -C $source rev-parse HEAD)
  if ($LASTEXITCODE -ne 0 -or $head.Count -ne 1 -or [string]$head[0] -cne $ExpectedCommit) {
    throw "Tunnel adapter source HEAD does not match ExpectedCommit."
  }
  $status = @(& git -c "safe.directory=$safeRoot" -C $source status --porcelain=v1 --untracked-files=all)
  if ($LASTEXITCODE -ne 0 -or $status.Count -ne 0) {
    throw "Tunnel adapter publishing with ExpectedCommit requires a clean Git worktree."
  }
}

foreach ($name in $script:AdapterFiles) {
  $sourceFile = Join-Path $adapterSource $name
  Assert-NoReparseChain $sourceFile "Tunnel adapter source file"
  if (-not (Test-Path -LiteralPath $sourceFile -PathType Leaf)) { throw "Tunnel adapter source file is missing: $name" }
  if ($name.EndsWith('.ps1')) { Assert-PowerShellParses $sourceFile }
  else { [void]([IO.File]::ReadAllText($sourceFile) | ConvertFrom-Json -AsHashtable) }
}
$contractTest = Join-Path $adapterSource "test-tunnel-adapter.ps1"
Assert-NoReparseChain $contractTest "Tunnel adapter contract test"
if (-not (Test-Path -LiteralPath $contractTest -PathType Leaf)) { throw "Tunnel adapter contract test is missing." }
Assert-PowerShellParses $contractTest
& $contractTest
if (-not $? -or $LASTEXITCODE -ne 0) { throw "Tunnel adapter decoupling contract test failed." }

$adapterRoot = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) "ForgeMCP-TunnelAdapter-v4"
$destination = Join-Path $adapterRoot "runtime"
$transactionRoot = Join-Path $adapterRoot (".runtime-staging-{0}" -f [Guid]::NewGuid().ToString("N"))
$backup = Join-Path $adapterRoot (".runtime-backup-{0}" -f [Guid]::NewGuid().ToString("N"))

if (-not (Test-Path -LiteralPath $adapterRoot)) { [IO.Directory]::CreateDirectory($adapterRoot) | Out-Null }
Set-PrivateAcl $adapterRoot
[IO.Directory]::CreateDirectory($transactionRoot) | Out-Null
Set-PrivateAcl $transactionRoot

try {
  $manifestFiles = [Collections.Generic.List[object]]::new()
  foreach ($name in $script:AdapterFiles) {
    $sourceFile = Join-Path $adapterSource $name
    $target = Join-Path $transactionRoot $name
    Copy-Item -LiteralPath $sourceFile -Destination $target
    Set-PrivateAcl $target
    $item = Get-Item -LiteralPath $target -Force
    [void]$manifestFiles.Add([ordered]@{
        path = $name
        bytes = [int64]$item.Length
        sha256 = (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash.ToLowerInvariant()
      })
  }
  $manifest = [ordered]@{
    formatVersion = [int64]1
    product = "ForgeMCP-Tunnel-Adapter"
    sourceCommit = if ($ExpectedCommit) { $ExpectedCommit } else { $null }
    controllerSid = Get-CurrentSid
    files = @($manifestFiles)
  }
  $manifestPath = Join-Path $transactionRoot "adapter-manifest.json"
  [IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
  Set-PrivateAcl $manifestPath

  if (Test-Path -LiteralPath $destination) {
    Assert-NoReparseChain $destination "Installed tunnel adapter"
    if (-not (Test-Path -LiteralPath $destination -PathType Container)) { throw "Installed tunnel adapter path is not a directory." }
    [IO.Directory]::Move($destination, $backup)
  }
  try {
    [IO.Directory]::Move($transactionRoot, $destination)
  } catch {
    if ((Test-Path -LiteralPath $backup -PathType Container) -and -not (Test-Path -LiteralPath $destination)) {
      [IO.Directory]::Move($backup, $destination)
    }
    throw
  }
  if (Test-Path -LiteralPath $backup -PathType Container) { Remove-Item -LiteralPath $backup -Recurse -Force }
  Set-PrivateAcl $destination
  foreach ($file in Get-ChildItem -LiteralPath $destination -File -Force) { Set-PrivateAcl $file.FullName }

  Write-Host "ForgeMCP tunnel adapter published independently of ForgeMCP Core."
  Write-Host "Adapter root: $destination"
  Write-Host "Launcher: $(Join-Path $destination 'start-forgemcp-tunnel.ps1')"
  Write-Host "Core bridge: $(Join-Path $destination 'invoke-core.ps1')"
  Write-Host "Only Tunnel adapter runtime files were modified; Tunnel configuration and credentials were not changed."
} finally {
  if (Test-Path -LiteralPath $transactionRoot -PathType Container) { Remove-Item -LiteralPath $transactionRoot -Recurse -Force }
  if (Test-Path -LiteralPath $backup -PathType Container) {
    if (-not (Test-Path -LiteralPath $destination)) { [IO.Directory]::Move($backup, $destination) }
    elseif (Test-Path -LiteralPath $backup) { Remove-Item -LiteralPath $backup -Recurse -Force }
  }
}

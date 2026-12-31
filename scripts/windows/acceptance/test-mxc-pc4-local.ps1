#Requires -Version 7.0
# PC4 per-call MXC host-loopback (001) acceptance using temporary copies of rebuilt
# release binaries and synthetic projects under a normal non-elevated Windows x64 session.
# Never elevates, never modifies firewall rules or product settings, and omits private IPs/paths from output.
[CmdletBinding()]
param(
  [string]$HostAddress = '127.0.0.1',
  [switch]$SkipBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) { throw 'Use Windows x64.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal, non-elevated session.'
}

$ip = [Net.IPAddress]::Parse($HostAddress)
if ($ip.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork -or $ip.ToString() -cne $HostAddress) {
  throw 'HostAddress must be an IPv4 address in dotted decimal form.'
}
if ($HostAddress -cne '127.0.0.1') {
  $assigned = @(Get-NetIPAddress -AddressFamily IPv4 -Type Unicast -AddressState Preferred |
    Where-Object { $_.IPAddress -ceq $HostAddress })
  if ($assigned.Count -ne 1) {
    throw 'HostAddress must be 127.0.0.1 or a unique preferred IPv4 address on this host.'
  }
}

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..')).Path
if (-not $SkipBuild) {
  Push-Location -LiteralPath $root
  try {
    & cargo build --release --locked --offline -p forgemcp-server --bin forgemcp --example pc4-network-acceptance -p forgemcp-native-sandbox --bin forgemcp-native-sandbox
    if ($LASTEXITCODE) { throw 'PC4 release build failed.' }
  } finally { Pop-Location }
}

$lock = [IO.File]::ReadAllText((Join-Path $root 'Cargo.lock'))
$sdk = [regex]::Match($lock, '(?m)^name = "mxc-sdk"\r?\nversion = "([^"]+)"')
if (!$sdk.Success) { throw 'Cannot identify the locked MXC SDK.' }

# Doctor gate must pass before any PC4 container starts (and remains network=none).
$doctorOut = & (Join-Path $PSScriptRoot 'test-mxc-source-local.ps1') -DoctorOnly
if ($LASTEXITCODE) { throw 'MXC doctor failed.' }

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$labName = 'ForgeMCP-pc4-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $labName
[void](New-Item -ItemType Directory -Path $lab)

try {
  $bin = Join-Path $lab 'runtime'
  $data = Join-Path $lab 'registry'
  $alpha = Join-Path $lab 'projects\alpha'
  $beta = Join-Path $lab 'projects\beta'
  $toolsRoot = Join-Path $lab 'tools-root'
  $goroot = Join-Path $lab 'synthetic-go'
  [void](New-Item -ItemType Directory -Path $bin,$alpha,$beta,(Join-Path $toolsRoot 'bin'),(Join-Path $goroot 'bin'),(Join-Path $goroot 'src\runtime'),(Join-Path $goroot 'pkg\tool'))

  Copy-Item -LiteralPath (Join-Path $root 'target\release\forgemcp.exe') -Destination (Join-Path $bin 'forgemcp.exe')
  Copy-Item -LiteralPath (Join-Path $root 'target\release\forgemcp-native-sandbox.exe') -Destination (Join-Path $bin 'forgemcp-native-sandbox.exe')
  Copy-Item -LiteralPath (Join-Path $root 'target\release\examples\pc4-network-acceptance.exe') -Destination (Join-Path $bin 'pc4-network-acceptance.exe')

  $controller = Join-Path $bin 'forgemcp.exe'
  $helper = Join-Path $bin 'forgemcp-native-sandbox.exe'
  $harness = Join-Path $bin 'pc4-network-acceptance.exe'

  # Populate synthetic projects, Git repository, read-only tool dir and synthetic Go binding.
  [IO.File]::WriteAllText((Join-Path $alpha 'readme.txt'), 'alpha-readme')
  [IO.File]::WriteAllText((Join-Path $alpha 'go.mod'), "module example.com/pc4`n`ngo 1.24.0`n")
  [IO.File]::WriteAllText((Join-Path $beta 'secret-beta.txt'), 'beta-secret')
  [IO.File]::WriteAllText((Join-Path $toolsRoot 'tool-marker.txt'), 'tool-ok')
  Copy-Item -LiteralPath $controller -Destination (Join-Path $toolsRoot 'bin\pc4-fixture-tool.exe')
  Copy-Item -LiteralPath $controller -Destination (Join-Path $goroot 'bin\go.exe')
  [IO.File]::WriteAllText((Join-Path $goroot 'VERSION'), "go1.24.0`n")

  $gitConfig = Join-Path $lab 'fixture.gitconfig'
  [IO.File]::WriteAllText($gitConfig, "[user]`n`tname = PC4 Fixture`n`temail = pc4@example.invalid`n")
  $prevGitConfig = $env:GIT_CONFIG_GLOBAL
  $env:GIT_CONFIG_GLOBAL = $gitConfig
  try {
    & git -C $alpha init -q
    if ($LASTEXITCODE) { throw 'git init failed.' }
    & git -C $alpha add readme.txt go.mod
    if ($LASTEXITCODE) { throw 'git add failed.' }
    & git -C $alpha commit -q -m 'initial pc4 fixture'
    if ($LASTEXITCODE) { throw 'git commit failed.' }
  } finally {
    if ($null -eq $prevGitConfig) { Remove-Item Env:GIT_CONFIG_GLOBAL -ErrorAction SilentlyContinue }
    else { $env:GIT_CONFIG_GLOBAL = $prevGitConfig }
  }

  function Invoke-Ctrl([string[]]$Arguments) {
    $out = & $controller --data-root $data project @Arguments
    if ($LASTEXITCODE -ne 0) { throw "forgemcp project $($Arguments -join ' ') failed." }
    return $out
  }

  $null = Invoke-Ctrl @('add', $alpha, '--alias', 'alpha', '--enable-shell')
  $null = Invoke-Ctrl @('add', $beta, '--alias', 'beta', '--enable-shell')
  $null = Invoke-Ctrl @('access', 'alpha', 'gateway', 'sandboxed-exec')
  $alphaId = ((Invoke-Ctrl @('list', '--json') | ConvertFrom-Json) | Where-Object alias -eq 'alpha').projectId
  $null = Invoke-Ctrl @('tools', 'alpha', 'add', $toolsRoot, '--project-id', $alphaId)

  # Configure built-in Go binding + custom append script on alpha via official local CLI.
  $draft = Invoke-Ctrl @('tools', 'alpha', 'environment', '--project-id', $alphaId) | ConvertFrom-Json
  $configurePayload = [ordered]@{
    revision = $draft.revision
    ids = 'go'
    mode = 'append'
    script = "`$env:FORGEMCP_PC4_SETUP_RAN = 'append-ok'"
    bindings = [ordered]@{
      go = [ordered]@{
        goroot = [ordered]@{ path = $goroot; version = 'go1.24.0' }
        gomodcache = [ordered]@{ path = $null; version = $null }
      }
    }
  } | ConvertTo-Json -Depth 8 -Compress
  $configurePayload | & $controller --data-root $data project tools alpha configure --project-id $alphaId | Out-Null
  if ($LASTEXITCODE -ne 0) { throw 'forgemcp configure environment failed.' }

  # Tool discovery check runs offline and finds our granted synthetic tool.
  $toolCheck = Invoke-Ctrl @('tools', 'alpha', 'check', 'pc4-fixture-tool.exe', '--project-id', $alphaId) | ConvertFrom-Json
  $foundFixture = @($toolCheck.tools | Where-Object { $_.name -eq 'pc4-fixture-tool.exe' -and $_.path -eq (Join-Path $toolsRoot 'bin\pc4-fixture-tool.exe') })
  if ($foundFixture.Count -ne 1) { throw 'Tool discovery check failed to locate granted synthetic tool.' }

  # Run real MXC PC4 acceptance binary.
  $resultJson = & $harness `
    --data-root $data `
    --helper $helper `
    --bind-ip $HostAddress `
    --alpha-root $alpha `
    --beta-root $beta `
    --tools-root $toolsRoot `
    --goroot $goroot
  if ($LASTEXITCODE -ne 0) { throw 'pc4-network-acceptance failed.' }

  $result = $resultJson | ConvertFrom-Json
  $summary = [ordered]@{
    windows = [Environment]::OSVersion.Version.ToString()
    sdk = $sdk.Groups[1].Value
    doctorPassed = $true
    toolDiscoveryOfflineVerified = $true
    addressKind = $result.addressKind
    family = $result.family
    unexpectedHostPackets = $result.unexpectedHostPackets
    dns = $result.dns
    checks = $result.checks
  }
  $summary | ConvertTo-Json -Depth 10
} finally {
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $labName -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Refusing to clean an unexpected PC4 directory.'
  }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

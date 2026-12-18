#Requires -Version 7.0

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$launcher = Join-Path $PSScriptRoot "start-forgemcp-tunnel.ps1"
$bridge = Join-Path $PSScriptRoot "invoke-core.ps1"
$publisher = Join-Path $PSScriptRoot "publish-tunnel-adapter.ps1"
$files = @($launcher, $bridge, $publisher)

foreach ($file in $files) {
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
    throw "Required Tunnel adapter test input is missing: $file"
  }
  $tokens = $null
  $errors = $null
  [Management.Automation.Language.Parser]::ParseFile($file, [ref]$tokens, [ref]$errors) | Out-Null
  if ($errors.Count -ne 0) {
    $summary = @($errors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join "; "
    throw "PowerShell parser validation failed for $(Split-Path $file -Leaf): $summary"
  }
}

$launcherText = [IO.File]::ReadAllText($launcher)
$bridgeText = [IO.File]::ReadAllText($bridge)
$publisherText = [IO.File]::ReadAllText($publisher)

foreach ($required in @(
    'ForgeMCP-TunnelAdapter-v4\state',
    'invoke-core.ps1',
    '$ConfigVersion = 7',
    '$GatewayProfile = "forgemcp-gateway"',
    'public static class AdapterFileIdentity',
    '$ReadKeyFromStdin',
    'ReadLine()',
    'DataProtectionScope]::CurrentUser',
    'CONTROL_PLANE_API_KEY'
  )) {
  if (-not $launcherText.Contains($required, [StringComparison]::Ordinal)) {
    throw "Tunnel launcher is missing its adapter-owned contract marker: $required"
  }
}

foreach ($forbidden in @(
    'AddProject',
    'RemoveProject',
    'ListProjects',
    'ExpectedProjectKeys',
    'ExpectedProfileKeys',
    'projectRoot',
    'stateRoot',
    'sandboxed-exec',
    'CandidateRuntime',
    'ActivateInstallation',
    'Get-VerifiedActiveForgeMcpCore',
    'ForgeMCP-v4\core\invoke-active-forgemcp.ps1',
    'active.json',
    'install-manifest.json',
    'connection.installRoot',
    'connection.packageId',
    'connection.installManifestSha256',
    'MCP_WINDOWS_ACL_CONFIRMED',
    'MCP_NATIVE_SANDBOX_MANIFEST',
    'MCP_RUNNER_BACKEND',
    'NativeManifestVersion',
    'native-sandbox',
    'forgemcp.exe',
    'forgemcp-native-sandbox',
    'forgemcp-runner-service',
    'ForgeMCP\tunnel-v5',
    'ForgeMCP\adapter\tunnel'
  )) {
  if ($launcherText.Contains($forbidden, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Tunnel launcher crossed into Core ownership or legacy storage: $forbidden"
  }
}

foreach ($requiredBridge in @(
    'ForgeMCP-v4\core\invoke-active-forgemcp.ps1',
    '-Gateway -MaxAccess sandboxed-exec',
    'CONTROL_PLANE_API_KEY',
    'TUNNEL_CLIENT_PROFILE',
    'CLOUDFLARED_TUNNEL_TOKEN',
    'OPENAI_API_KEY',
    '& $coreCommand'
  )) {
  if (-not $bridgeText.Contains($requiredBridge, [StringComparison]::Ordinal)) {
    throw "Tunnel-to-Core bridge is missing its narrow integration marker: $requiredBridge"
  }
}
foreach ($forbiddenBridge in @(
    'DataRoot',
    'WorkspaceAlias',
    'StateRoot',
    'active.json',
    'install-manifest.json',
    'packageId',
    'installRoot',
    'Get-VerifiedActiveForgeMcpCore',
    'MCP_WINDOWS_ACL_CONFIRMED',
    'MCP_NATIVE_SANDBOX_MANIFEST',
    'MCP_RUNNER_BACKEND',
    'native-sandbox',
    'forgemcp.exe',
    'icacls.exe',
    'Get-Acl'
  )) {
  if ($bridgeText.Contains($forbiddenBridge, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Tunnel-to-Core bridge crossed beyond environment scrubbing and command forwarding: $forbiddenBridge"
  }
}

$adapterFiles = [Regex]::Match($publisherText, '(?s)\$script:AdapterFiles\s*=\s*@\((.*?)\)')
if (-not $adapterFiles.Success) { throw "Tunnel adapter publisher file list could not be identified." }
$actualFiles = @(
  [Regex]::Matches($adapterFiles.Groups[1].Value, '"([^"]+)"') |
    ForEach-Object { $_.Groups[1].Value } |
    Sort-Object
)
$expectedFiles = @('invoke-core.ps1','start-forgemcp-tunnel.ps1','client-updates.ps1','client-compatibility.json') | Sort-Object
if ($actualFiles.Count -ne $expectedFiles.Count -or @(Compare-Object $actualFiles $expectedFiles).Count -ne 0) {
  throw "Tunnel adapter publisher must publish only the launcher, bridge and verified update policy."
}
foreach ($requiredPublisher in @('ForgeMCP-TunnelAdapter-v4', '"runtime"')) {
  if (-not $publisherText.Contains($requiredPublisher, [StringComparison]::Ordinal)) {
    throw "Tunnel adapter publisher is missing standalone runtime ownership: $requiredPublisher"
  }
}
foreach ($forbiddenPublisher in @(
    'cargo build',
    'publish-local-forgemcp.ps1',
    'active-core.ps1',
    'core-runtime-security.ps1',
    'invoke-active-forgemcp.ps1',
    'ForgeMCP\adapter',
    'ForgeMCP\tunnel-v5',
    'ForgeMCP state root does not exist'
  )) {
  if ($publisherText.Contains($forbiddenPublisher, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Tunnel adapter publisher crossed into Core publishing or legacy storage: $forbiddenPublisher"
  }
}

Write-Host "PASS: Tunnel adapter owns only its transport runtime/state and narrow Core bridge."

#Requires -Version 7.0

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$sourceRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot "..\.."))
$adapterRoot = Join-Path $sourceRoot "adapters\tunnel"
$desktopRoot = Join-Path $sourceRoot "scripts\windows"

$launcher = Join-Path $adapterRoot "start-forgemcp-tunnel.ps1"
$bridge = Join-Path $adapterRoot "invoke-core.ps1"
$adapterPublisher = Join-Path $adapterRoot "publish-tunnel-adapter.ps1"
$desktopCommand = Join-Path $desktopRoot "desktop-core.ps1"
$desktopBuilder = Join-Path $desktopRoot "build-desktop.ps1"
$desktopInstall = Join-Path $sourceRoot "desktop\windows\Installation.cs"

$clientUpdates = Join-Path $adapterRoot "client-updates.ps1"
$files = @($launcher, $bridge, $adapterPublisher, $clientUpdates, $desktopCommand, $desktopBuilder)
foreach ($file in $files) {
  if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
    throw "Architecture boundary test input is missing: $file"
  }
  $tokens = $null
  $errors = $null
  [Management.Automation.Language.Parser]::ParseFile($file, [ref]$tokens, [ref]$errors) | Out-Null
  if ($errors.Count -ne 0) {
    $summary = @($errors | ForEach-Object { "line $($_.Extent.StartLineNumber): $($_.Message)" }) -join "; "
    throw "PowerShell parser validation failed for $(Split-Path $file -Leaf): $summary"
  }
}

$launcherText = [IO.File]::ReadAllText($launcher) + [IO.File]::ReadAllText($clientUpdates)
$bridgeText = [IO.File]::ReadAllText($bridge)
$adapterPublisherText = [IO.File]::ReadAllText($adapterPublisher)

foreach ($forbiddenLauncher in @(
    'AddProject', 'RemoveProject', 'ListProjects', 'projectRoot', 'stateRoot', 'sandboxed-exec',
    'active.json', 'install-manifest.json', 'packageId', 'installRoot',
    'MCP_WINDOWS_ACL_CONFIRMED', 'MCP_NATIVE_SANDBOX_MANIFEST', 'MCP_RUNNER_BACKEND',
    'native-sandbox', 'forgemcp.exe'
  )) {
  if ($launcherText.Contains($forbiddenLauncher, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Tunnel launcher contains Core implementation detail: $forbiddenLauncher"
  }
}

foreach ($requiredBridge in @('ForgeMCP-v4\core\invoke-active-forgemcp.ps1', '-Gateway -MaxAccess sandboxed-exec', '& $coreCommand')) {
  if (-not $bridgeText.Contains($requiredBridge, [StringComparison]::Ordinal)) {
    throw "Tunnel bridge is missing the fixed Core command boundary: $requiredBridge"
  }
}
foreach ($forbiddenBridge in @(
    'DataRoot', 'WorkspaceAlias', 'StateRoot',
    'active.json', 'install-manifest.json', 'packageId', 'native-sandbox', 'forgemcp.exe'
  )) {
  if ($bridgeText.Contains($forbiddenBridge, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Tunnel bridge contains Core implementation detail: $forbiddenBridge"
  }
}

$desktopCommandText = [IO.File]::ReadAllText($desktopCommand)
$builder = [IO.File]::ReadAllText($desktopBuilder)
$desktop = [IO.File]::ReadAllText($desktopInstall)
foreach ($group in @('CoreFiles','AdapterFiles','RemoteFiles')) {
  $list = [Regex]::Match($desktop, "$group\s*=\s*\{([^}]+)\}")
  if (-not $list.Success) { throw "Missing package declaration $group" }
  $actual = @([Regex]::Matches($list.Groups[1].Value, '"([^"]+)"') | ForEach-Object { $_.Groups[1].Value })
  $expected = if ($group -eq 'CoreFiles') {
    @('forgemcp.exe','forgemcp-native-sandbox.exe','invoke-active-forgemcp.ps1')
  } elseif ($group -eq 'RemoteFiles') {
    @('forgemcp-remote.exe')
  } else {
    @('invoke-core.ps1','start-forgemcp-tunnel.ps1','client-updates.ps1','client-compatibility.json')
  }
  if (@(Compare-Object $expected $actual).Count -gt 0) { throw "Desktop package boundary changed in $group" }
  foreach ($resource in $expected) {
    $owner = if ($group -eq 'AdapterFiles') { 'adapter' } elseif ($resource.EndsWith('.exe')) { 'release' } else { 'PSScriptRoot' }
    $inputName = if ($resource -eq 'invoke-active-forgemcp.ps1') { 'desktop-core.ps1' } else { $resource }
    $binding = "'$resource' = Join-Path `$$owner '$inputName'"
    if (!$builder.Contains($binding, [StringComparison]::Ordinal)) {
      throw "Desktop resource $resource is not supplied by $owner."
    }
  }
}
foreach ($forbidden in @('legacy','appcontainer','native-sandbox-acl','local-install-common','active.json','install-manifest.json')) {
  foreach ($text in @($desktopCommandText, $builder, $desktop)) {
    if ($text.Contains($forbidden, [StringComparison]::OrdinalIgnoreCase)) {
      throw "Desktop packaging must remain independent of retired provisioning scripts ($forbidden)"
    }
  }
}
if (-not $desktopCommandText.Contains('$script:ForgeMcpCoreBootstrapAbiVersion = 4')) {
  throw 'The desktop launcher does not declare the v4 gateway command boundary.'
}
if (-not $desktopCommandText.Contains('& $controller serve --client gateway --max-access $MaxAccess') -or
    -not $desktopCommandText.Contains('Get-FileHash')) {
  throw "Desktop Core must verify the runtime and forward only the gateway contract."
}
foreach ($word in @('tunnel-client', 'CONTROL_PLANE', 'OPENAI_API_KEY', 'ForgeMCP-TunnelAdapter')) {
  if ($desktopCommandText.Contains($word, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Core bootstrap contains a transport-owned detail: $word"
  }
}
foreach ($name in @('CONTROL_PLANE_API_KEY', 'CONTROL_PLANE_TUNNEL_ID', 'TUNNEL_CLIENT_PROFILE', 'OPENAI_API_KEY')) {
  if (!$bridgeText.Contains('"' + $name + '"', [StringComparison]::Ordinal)) {
    throw "Adapter bridge no longer lists $name for removal before invoking Core."
  }
}
if (-not $adapterPublisherText.Contains('ForgeMCP-TunnelAdapter-v4', [StringComparison]::Ordinal) -or
    $adapterPublisherText.Contains('ForgeMCP state root does not exist', [StringComparison]::OrdinalIgnoreCase)) {
  throw "Tunnel adapter publisher is not standalone from Core state."
}

$remote = Join-Path $sourceRoot 'adapters\remote'
$manifest = [IO.File]::ReadAllText((Join-Path $remote 'Cargo.toml'))
if ($manifest -match '(?m)^\s*forgemcp[-_][\w-]+(?:\.workspace)?\s*=') {
  throw 'Remote adapter must not link Core implementation crates.'
}
$session = [IO.File]::ReadAllText((Join-Path $remote 'src\session.rs'))
foreach ($marker in @('Command::new(&config.core)', 'command.env_clear()', '"serve"', '"--client"', '"--max-access"', 'kill_on_drop(true)')) {
  if (!$session.Contains($marker, [StringComparison]::Ordinal)) { throw "Remote stdio boundary missing $marker" }
}
$runtime = [IO.File]::ReadAllText((Join-Path $remote 'src\main.rs'))
if (!$runtime.Contains('TcpListener::bind((Ipv4Addr::LOCALHOST,')) { throw 'Remote service must bind only to IPv4 loopback.' }
foreach ($file in (Get-ChildItem -LiteralPath (Join-Path $remote 'src') -Recurse -File -Filter '*.rs')) {
  $text = [IO.File]::ReadAllText($file.FullName)
  if ($text -match '(?i)registry\.json|forgemcp-native-sandbox|invoke-core\.ps1|start-forgemcp-tunnel|CONTROL_PLANE_API_KEY|dpapi') {
    throw "Remote adapter contains a private implementation detail in $($file.Name)"
  }
}
Write-Host "PASS independent Core, Tunnel and loopback MCP adapter with fixed local commands."

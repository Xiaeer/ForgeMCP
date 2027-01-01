#Requires -Version 7.0

[CmdletBinding(PositionalBinding = $false)]
param(
  [string]$CoreCommand = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if (-not $IsWindows) { throw "ForgeMCP Tunnel adapter is Windows-only." }

# Transport-owned secrets and client configuration must terminate at the
# adapter boundary. The Core bootstrap receives only its CLI contract and the
# ordinary process environment; it never needs to know Tunnel/OpenAI names.
$transportEnvironment = @(
  "CONTROL_PLANE_API_KEY",
  "CONTROL_PLANE_BASE_URL",
  "CONTROL_PLANE_TUNNEL_ID",
  "CONTROL_PLANE_URL_PATH",
  "CONTROL_PLANE_ORGANIZATION_ID",
  "CONTROL_PLANE_CLIENT_CERT",
  "CONTROL_PLANE_CLIENT_KEY",
  "CLOUDFLARED_TUNNEL_TOKEN",
  "CLOUDFLARED_MANAGED",
  "CLOUDFLARED_PATH",
  "CLOUDFLARED_READY_TIMEOUT",
  "CONTROL_PLANE_EXTRA_HEADERS",
  "TUNNEL_CLIENT_CONFIG",
  "TUNNEL_CLIENT_PROFILE",
  "TUNNEL_CLIENT_PROFILE_FILE",
  "TUNNEL_CLIENT_PROFILE_DIR",
  "XDG_CONFIG_HOME",
  "http_proxy",
  "https_proxy",
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "ALL_PROXY",
  "all_proxy",
  "NO_PROXY",
  "no_proxy",
  "TUNNEL_CLIENT_HTTP_PROXY",
  "CONTROL_PLANE_HTTP_PROXY",
  "MCP_HTTP_PROXY",
  "HARPOON_HTTP_PROXY",
  "NODE_OPTIONS",
  "MCP_COMMAND",
  "MCP_SERVER_URL",
  "MCP_EXTRA_HEADERS",
  "MCP_DISCOVERY_EXTRA_HEADERS",
  "MCP_CLIENT_CERT",
  "MCP_CLIENT_KEY",
  "OPENAI_API_KEY"
)
foreach ($name in $transportEnvironment) {
  Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue
}

$coreCommand = if ([string]::IsNullOrWhiteSpace($CoreCommand)) {
  Join-Path `
    ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) `
    "ForgeMCP-v4\core\invoke-active-forgemcp.ps1"
} else {
  [IO.Path]::GetFullPath($CoreCommand)
}
if (-not (Test-Path -LiteralPath $coreCommand -PathType Leaf)) {
  throw "ForgeMCP Core command is unavailable."
}
if ([IO.Path]::GetExtension($coreCommand) -ine ".ps1") {
  throw "ForgeMCP Core command must be a PowerShell Core command ABI wrapper."
}

$global:LASTEXITCODE = 0
& $coreCommand -Gateway -MaxAccess sandboxed-exec
$exitCode = $LASTEXITCODE
if ($null -eq $exitCode) { $exitCode = if ($?) { 0 } else { 1 } }
exit [int]$exitCode

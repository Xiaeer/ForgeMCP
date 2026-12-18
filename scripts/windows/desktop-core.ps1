#Requires -Version 7.0
[CmdletBinding(PositionalBinding = $false)]
param(
  [Parameter(Mandatory = $true)]
  [switch]$Gateway,

  [ValidateSet("read-only", "edit", "sandboxed-exec")]
  [string]$MaxAccess = "edit"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$script:ForgeMcpCoreBootstrapAbiVersion = 4
if (-not $IsWindows -or -not $Gateway) { throw "The Windows gateway is required." }
$manifest = Join-Path $PSScriptRoot 'core.sha256'
$expected = [IO.File]::ReadAllLines($manifest)
if ($expected.Count -ne 2) { throw "Invalid desktop Core manifest." }
$files = @('forgemcp.exe','forgemcp-native-sandbox.exe')
for ($i = 0; $i -lt $files.Count; $i++) {
  $file = Get-Item -LiteralPath (Join-Path $PSScriptRoot $files[$i]) -Force
  if ($file.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
      $expected[$i] -notmatch '^[0-9a-f]{64}$' -or
      (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ine $expected[$i]) {
    throw "ForgeMCP executable changed. Repair the installation."
  }
}
$controller = Join-Path $PSScriptRoot 'forgemcp.exe'
& $controller serve --client gateway --max-access $MaxAccess
exit [int]$LASTEXITCODE

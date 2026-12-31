#Requires -Version 7.0
# PC2 local IPv4 samples only. No project input, external target or firewall change.
[CmdletBinding()]
param([string]$HostAddress)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) { throw 'Use Windows x64.' }
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal, non-elevated session.'
}

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\..')).Path
$address = '127.0.0.1'
$category = 'loopback'
if ($HostAddress) {
  $ip = [Net.IPAddress]::Parse($HostAddress)
  if ($ip.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork -or
      [Net.IPAddress]::IsLoopback($ip) -or $ip.ToString() -cne $HostAddress) {
    throw 'Supply one local non-loopback IPv4 address in dotted decimal form.'
  }
  $assigned = @(Get-NetIPAddress -AddressFamily IPv4 -Type Unicast -AddressState Preferred |
    Where-Object { $_.IPAddress -ceq $HostAddress })
  if ($assigned.Count -ne 1) { throw 'A unique local interface address is required.' }
  $profiles = @(Get-NetConnectionProfile -InterfaceIndex $assigned[0].InterfaceIndex)
  if ($profiles.Count -ne 1) { throw 'A unique Windows network category is required.' }
  $category = $profiles[0].NetworkCategory.ToString()
  $address = $HostAddress
}

Push-Location -LiteralPath $root
try {
  & cargo build --release --locked --offline -p forgemcp-server --bin forgemcp -p forgemcp-native-sandbox --bin forgemcp-native-sandbox --example pc2-network
  if ($LASTEXITCODE) { throw 'PC2 release build failed.' }
} finally { Pop-Location }

$lock = [IO.File]::ReadAllText((Join-Path $root 'Cargo.lock'))
$sdk = [regex]::Match($lock, '(?m)^name = "mxc-sdk"\r?\nversion = "([^"]+)"')
if (!$sdk.Success) { throw 'Cannot identify the locked MXC SDK.' }
[ordered]@{
  windows = [Environment]::OSVersion.Version.ToString()
  sdk = $sdk.Groups[1].Value
  networkCategory = $category
  family = 'IPv4'
  pending = @('independent-private-peer','public-egress','public-ingress','controlled-dns','IPv6')
} | ConvertTo-Json -Compress

# A failed doctor must stop the run before any experimental listener starts.
& (Join-Path $PSScriptRoot 'test-mxc-source-local.ps1') -DoctorOnly
if ($LASTEXITCODE) { throw 'MXC doctor failed.' }

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-pc2-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $name
[void](New-Item -ItemType Directory -Path $lab)
try {
  $project = Join-Path $lab 'sample project'
  [void](New-Item -ItemType Directory -Path $project)
  $probe = Join-Path $project 'pc2-network.exe'
  Copy-Item -LiteralPath (Join-Path $root 'target\release\examples\pc2-network.exe') -Destination $probe
  & $probe --matrix $address
  if ($LASTEXITCODE) { throw 'Review PC2 errors or conflicting observations.' }
} finally {
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $name -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
    throw 'Refusing to clean an unexpected PC2 directory.'
  }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

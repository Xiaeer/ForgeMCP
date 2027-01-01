#Requires -Version 7.0

[CmdletBinding(DefaultParameterSetName = "Run")]
param(
  [Parameter(Mandatory = $true, ParameterSetName = "ConfigureConnection")]
  [switch]$ConfigureConnection,

  [Parameter(Mandatory = $true, ParameterSetName = "RotateApiKey")]
  [switch]$RotateApiKey,

  [Parameter(Mandatory = $true, ParameterSetName = "CheckClientUpdate")]
  [switch]$CheckClientUpdate,

  [Parameter(Mandatory = $true, ParameterSetName = "ClientStatus")]
  [switch]$ClientStatus,

  [Parameter(Mandatory = $true, ParameterSetName = "ConnectionSettings")]
  [switch]$ConnectionSettings,

  [Parameter(Mandatory = $true, ParameterSetName = "UpdateClient")]
  [switch]$UpdateClient,

  [Parameter(Mandatory = $true, ParameterSetName = "RollbackClient")]
  [switch]$RollbackClient,

  [Parameter(Mandatory = $true, ParameterSetName = "UpdateClient")]
  [Parameter(Mandatory = $true, ParameterSetName = "RollbackClient")]
  [string]$ExpectedVersion,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [string]$TunnelClientPath,

  [Parameter(Mandatory = $true, ParameterSetName = "ConfigureConnection")]
  [string]$TunnelId,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [string]$ProxyUrl = "",

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [ValidateSet("system","direct","manual")]
  [string]$ProxyMode,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [ValidatePattern('^[a-fA-F0-9]{64}$')]
  [string]$ExpectedConfigHash,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [switch]$KeepApiKey,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [Parameter(ParameterSetName = "RotateApiKey")]
  [Security.SecureString]$ControlPlaneApiKey,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [switch]$Force,

  [Parameter(ParameterSetName = "ConfigureConnection")]
  [switch]$ReadKeyFromStdin,

  [string]$ConfigPath = (Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) "ForgeMCP-TunnelAdapter-v4\state\config.json")
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ConfigVersion = 8
$CredentialVersion = 1
$SystemSid = "S-1-5-18"
$GatewayProfile = "forgemcp-gateway"
$ManagedEnvironmentNames = @(
  "CONTROL_PLANE_API_KEY",
  "OPENAI_API_KEY",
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
  "MCP_COMMAND",
  "MCP_SERVER_URL",
  "MCP_EXTRA_HEADERS",
  "MCP_DISCOVERY_EXTRA_HEADERS",
  "MCP_CLIENT_CERT",
  "MCP_CLIENT_KEY",
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "ALL_PROXY",
  "NO_PROXY",
  "TUNNEL_CLIENT_HTTP_PROXY",
  "CONTROL_PLANE_HTTP_PROXY",
  "MCP_HTTP_PROXY",
  "HARPOON_HTTP_PROXY",
  "NODE_OPTIONS"
)
$ExpectedConfigKeys = @("version", "connection")
$LegacyConnectionKeys = @(
  "tunnelClientPath",
  "tunnelClientSha256",
  "tunnelId",
  "proxyUrl",
  "credentialFile",
  "profileDirectory",
  "gatewayProfile"
)
$ExpectedConnectionKeys = $LegacyConnectionKeys + "proxyMode"

if (-not ("ForgeMcp.AdapterFileIdentity" -as [type])) {
  Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
namespace ForgeMcp {
  public static class AdapterFileIdentity {
    [StructLayout(LayoutKind.Sequential)]
    private struct ByHandleFileInformation {
      public uint FileAttributes;
      public System.Runtime.InteropServices.ComTypes.FILETIME CreationTime;
      public System.Runtime.InteropServices.ComTypes.FILETIME LastAccessTime;
      public System.Runtime.InteropServices.ComTypes.FILETIME LastWriteTime;
      public uint VolumeSerialNumber;
      public uint FileSizeHigh;
      public uint FileSizeLow;
      public uint NumberOfLinks;
      public uint FileIndexHigh;
      public uint FileIndexLow;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(
      SafeFileHandle file,
      out ByHandleFileInformation information);

    public static uint GetLinkCount(string path) {
      using (SafeFileHandle handle = File.OpenHandle(
        path, FileMode.Open, FileAccess.Read,
        FileShare.ReadWrite | FileShare.Delete, FileOptions.None)) {
        ByHandleFileInformation information;
        if (!GetFileInformationByHandle(handle, out information)) {
          throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        return information.NumberOfLinks;
      }
    }
  }

  // Read the current user's Windows settings directly. HttpClient.DefaultProxy
  // can already have cached a proxy from the parent process environment.
  public static class TunnelSystemProxy {
    [StructLayout(LayoutKind.Sequential)]
    private struct Settings {
      public int AutoDetect;
      public IntPtr Script, Proxy, Bypass;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Options {
      public uint Flags, Detection;
      public IntPtr Script, Reserved;
      public uint ReservedFlags, AutoLogon;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Result {
      public uint Access;
      public IntPtr Proxy, Bypass;
    }
    [DllImport("winhttp.dll", SetLastError=true)]
    private static extern bool WinHttpGetIEProxyConfigForCurrentUser(out Settings settings);
    [DllImport("winhttp.dll", SetLastError=true, CharSet=CharSet.Unicode, ExactSpelling=true)]
    private static extern IntPtr WinHttpOpen(string agent, uint access, string proxy, string bypass, uint flags);
    [DllImport("winhttp.dll", SetLastError=true, CharSet=CharSet.Unicode, ExactSpelling=true)]
    private static extern bool WinHttpGetProxyForUrl(IntPtr session, string url, ref Options options, out Result result);
    [DllImport("winhttp.dll")]
    private static extern bool WinHttpCloseHandle(IntPtr session);
    [DllImport("kernel32.dll")]
    private static extern IntPtr GlobalFree(IntPtr memory);

    public static string[] Resolve(string url) {
      const uint noProxy = 1, namedProxy = 3, autoDetect = 1, configUrl = 2, dhcpAndDns = 3;
      const int settingsNotFound = 2, detectionFailed = 12180;
      Settings settings;
      if (!WinHttpGetIEProxyConfigForCurrentUser(out settings)) {
        int error = Marshal.GetLastWin32Error();
        if (error == settingsNotFound) return new string[] { "", "" };
        throw new System.ComponentModel.Win32Exception(error);
      }
      try {
        if (settings.Script != IntPtr.Zero || settings.AutoDetect != 0) {
          var options = new Options { Script = settings.Script };
          if (settings.Script != IntPtr.Zero) options.Flags = configUrl;
          if (settings.AutoDetect != 0) {
            options.Flags |= autoDetect;
            options.Detection = dhcpAndDns;
          }
          var session = WinHttpOpen("ForgeMCP", noProxy, null, null, 0);
          if (session == IntPtr.Zero) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
          try {
            Result result;
            if (WinHttpGetProxyForUrl(session, url, ref options, out result)) {
              try {
                if (result.Access == noProxy) return new string[] { "", "" };
                if (result.Access != namedProxy || result.Proxy == IntPtr.Zero)
                  throw new InvalidOperationException("Unsupported proxy result.");
                return new[] { Marshal.PtrToStringUni(result.Proxy), Marshal.PtrToStringUni(result.Bypass) };
              } finally { GlobalFree(result.Proxy); GlobalFree(result.Bypass); }
            }
            // No WPAD service is common. An explicit PAC error must not turn into DIRECT.
            int error = Marshal.GetLastWin32Error();
            if (error != detectionFailed || settings.Script != IntPtr.Zero)
              throw new System.ComponentModel.Win32Exception(error);
          } finally { WinHttpCloseHandle(session); }
        }
        return new[] { Marshal.PtrToStringUni(settings.Proxy), Marshal.PtrToStringUni(settings.Bypass) };
      } finally { GlobalFree(settings.Script); GlobalFree(settings.Proxy); GlobalFree(settings.Bypass); }
    }
  }
}
'@
}

function Get-CurrentSid {
  return [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
}

function Get-ComparablePath([string]$Value) {
  return [IO.Path]::GetFullPath($Value).TrimEnd('\', '/').ToLowerInvariant()
}

function Test-PathWithin([string]$Candidate, [string]$Parent) {
  $candidateValue = Get-ComparablePath $Candidate
  $parentValue = Get-ComparablePath $Parent
  return $candidateValue -eq $parentValue -or $candidateValue.StartsWith("$parentValue\", [StringComparison]::OrdinalIgnoreCase)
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

function Resolve-StrictDirectory([string]$Value, [string]$Label) {
  $resolved = [IO.Path]::GetFullPath($Value)
  Assert-NoReparseChain $resolved $Label
  if (-not (Test-Path -LiteralPath $resolved -PathType Container)) {
    throw "$Label must be an existing directory."
  }
  $item = Get-Item -LiteralPath $resolved -Force
  $volumeRoot = [IO.Path]::GetPathRoot($item.FullName).TrimEnd('\', '/')
  if ($item.FullName.TrimEnd('\', '/') -ieq $volumeRoot) {
    throw "$Label must not be a filesystem volume root."
  }
  return $item.FullName.TrimEnd('\', '/')
}

function Resolve-StrictFile([string]$Value, [string]$Label) {
  $resolved = [IO.Path]::GetFullPath($Value)
  Assert-NoReparseChain $resolved $Label
  if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
    throw "$Label must be an existing regular file."
  }
  return (Get-Item -LiteralPath $resolved -Force).FullName
}

function Assert-SafeConfigLocation([string]$Value) {
  $fullPath = [IO.Path]::GetFullPath($Value)
  $canonicalTunnelRoot = [IO.Path]::GetFullPath((Join-Path `
      ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) `
      "ForgeMCP-TunnelAdapter-v4\state")).TrimEnd('\', '/')
  if (-not (Test-PathWithin $fullPath $canonicalTunnelRoot) -or
      (Get-ComparablePath $fullPath) -eq (Get-ComparablePath $canonicalTunnelRoot)) {
    throw "ConfigPath must be a file inside the standalone ForgeMCP Tunnel adapter state directory."
  }
  if ([IO.Path]::GetExtension($fullPath) -ine ".json") {
    throw "ConfigPath must use the .json extension so adapter state remains enumerable."
  }
  $parent = [IO.Path]::GetFullPath((Split-Path $fullPath -Parent)).TrimEnd('\', '/')
  $volumeRoot = [IO.Path]::GetPathRoot($parent).TrimEnd('\', '/')
  if ($parent -ieq $volumeRoot) {
    throw "ConfigPath must use a dedicated private directory, not a filesystem volume root."
  }
  Assert-NoReparseChain $parent "ConfigPath parent"
  $broadUserDirectories = @(
    [Environment]::GetFolderPath([Environment+SpecialFolder]::UserProfile),
    [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData),
    [Environment]::GetFolderPath([Environment+SpecialFolder]::ApplicationData)
  )
  foreach ($directory in $broadUserDirectories) {
    if ($directory -and (Get-ComparablePath $parent) -eq (Get-ComparablePath $directory)) {
      throw "ConfigPath must use a dedicated private subdirectory."
    }
  }
  if ((Test-Path -LiteralPath $fullPath) -and -not (Test-Path -LiteralPath $fullPath -PathType Leaf)) {
    throw "ConfigPath must identify a regular file."
  }
  return $fullPath
}

function Get-CanonicalTunnelRoot {
  return [IO.Path]::GetFullPath((Join-Path `
      ([Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)) `
      "ForgeMCP-TunnelAdapter-v4\state")).TrimEnd('\', '/')
}

function Get-CoreAdapterCommand {
  return Resolve-StrictFile (Join-Path $PSScriptRoot "invoke-core.ps1") "ForgeMCP Tunnel-to-Core adapter command"
}

function Assert-TunnelId([string]$Value) {
  if ($Value -cnotmatch '\Atunnel_[a-z0-9]{32}\z') {
    throw "TunnelId must use tunnel_ followed by exactly 32 lowercase letters or digits."
  }
}

function Assert-ExactKeys([Collections.IDictionary]$Value, [string[]]$Expected, [string]$Label) {
  $actual = @($Value.Keys | ForEach-Object { [string]$_ } | Sort-Object)
  $wanted = @($Expected | Sort-Object)
  $differences = @(Compare-Object $actual $wanted)
  if ($actual.Count -ne $wanted.Count -or $differences.Count -ne 0) {
    throw "$Label contains missing or unknown fields."
  }
}

function Set-PrivatePathOwner([string]$Value, [string]$Label) {
  $currentSid = Get-CurrentSid
  $owner = (Get-Acl -LiteralPath $Value).GetOwner([Security.Principal.SecurityIdentifier]).Value
  if ($owner -eq $currentSid -or $owner -eq $SystemSid) { return }

  $currentAccount = [Security.Principal.WindowsIdentity]::GetCurrent().Name
  & icacls.exe $Value /setowner $currentAccount | Out-Null
  if ($LASTEXITCODE -ne 0) {
    throw "Could not assign $Label ownership to the controller identity."
  }
  $owner = (Get-Acl -LiteralPath $Value).GetOwner([Security.Principal.SecurityIdentifier]).Value
  if ($owner -ne $currentSid) {
    throw "$Label ownership was not assigned to the controller identity."
  }
}

function New-PrivateDirectory([string]$Value) {
  Assert-NoReparseChain $Value "Private directory"
  if (-not (Test-Path -LiteralPath $Value)) {
    # Protect only a new adapter directory at creation time. An existing
    # directory must already pass the private-state check without ACL edits.
    $security = [Security.AccessControl.DirectorySecurity]::new()
    $security.SetAccessRuleProtection($true, $false)
    $current = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $security.SetOwner($current)
    $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
    foreach ($sid in @($current, [Security.Principal.SecurityIdentifier]::new($SystemSid))) {
      $security.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
          $sid, 'FullControl', $inherit, 'None', 'Allow'))
    }
    [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($Value), $security)
  }
  return Assert-PrivateDirectoryAcl $Value "Private directory"
}

function Set-PrivateFileAcl([string]$Value) {
  $file = Resolve-StrictFile $Value "Private file"
  $currentAccount = [Security.Principal.WindowsIdentity]::GetCurrent().Name
  & icacls.exe $file /inheritance:r /grant:r "${currentAccount}:F" "*${SystemSid}:F" | Out-Null
  if ($LASTEXITCODE -ne 0) {
    throw "Could not apply a private ACL to $file."
  }
  Set-PrivatePathOwner $file "private file"
}

function Assert-PrivateDirectoryAcl([string]$Value, [string]$Label) {
  $directory = Resolve-StrictDirectory $Value $Label
  $acl = Get-Acl -LiteralPath $directory
  if (-not $acl.AreAccessRulesProtected) {
    throw "$Label must have ACL inheritance disabled."
  }
  $currentSid = Get-CurrentSid
  $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
  if ($owner -ne $currentSid -and $owner -ne $SystemSid) {
    throw "$Label must be owned by the controller identity or SYSTEM."
  }
  $allowed = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  [void]$allowed.Add($currentSid)
  [void]$allowed.Add($SystemSid)
  $fullControl = [int64][Security.AccessControl.FileSystemRights]::FullControl
  $fullControlSids = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
    $sid = $rule.IdentityReference.Value
    if ($rule.IsInherited -or $rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow -or -not $allowed.Contains($sid)) {
      throw "$Label grants access outside the controller identity and SYSTEM."
    }
    if (([int64]$rule.FileSystemRights -band $fullControl) -eq $fullControl) {
      [void]$fullControlSids.Add($sid)
    }
  }
  if (-not $fullControlSids.Contains($currentSid) -or -not $fullControlSids.Contains($SystemSid)) {
    throw "$Label must grant FullControl to the controller identity and SYSTEM."
  }
  return $directory
}

function Assert-PrivateFileAcl([string]$Value, [string]$Label) {
  $file = Resolve-StrictFile $Value $Label
  $acl = Get-Acl -LiteralPath $file
  if (-not $acl.AreAccessRulesProtected) {
    throw "$Label must have ACL inheritance disabled."
  }
  $currentSid = Get-CurrentSid
  $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
  if ($owner -ne $currentSid -and $owner -ne $SystemSid) {
    throw "$Label must be owned by the controller identity or SYSTEM."
  }
  $allowed = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  [void]$allowed.Add($currentSid)
  [void]$allowed.Add($SystemSid)
  $fullControl = [int64][Security.AccessControl.FileSystemRights]::FullControl
  $fullControlSids = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
    $sid = $rule.IdentityReference.Value
    if ($rule.IsInherited -or $rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow -or -not $allowed.Contains($sid)) {
      throw "$Label grants access outside the controller identity and SYSTEM."
    }
    if (([int64]$rule.FileSystemRights -band $fullControl) -eq $fullControl) {
      [void]$fullControlSids.Add($sid)
    }
  }
  if (-not $fullControlSids.Contains($currentSid) -or -not $fullControlSids.Contains($SystemSid)) {
    throw "$Label must grant FullControl to the controller identity and SYSTEM."
  }
  return $file
}

function Resolve-PrivateConfigDirectoryChain(
  [string]$Parent,
  [string]$CanonicalRoot,
  [bool]$Create
) {
  $parentPath = [IO.Path]::GetFullPath($Parent).TrimEnd('\', '/')
  $rootPath = [IO.Path]::GetFullPath($CanonicalRoot).TrimEnd('\', '/')
  if (-not (Test-PathWithin $parentPath $rootPath)) {
    throw "ConfigPath parent escaped the standalone Tunnel adapter state directory."
  }
  $current = Assert-PrivateDirectoryAcl $rootPath "ForgeMCP Tunnel adapter state directory"
  $relative = [IO.Path]::GetRelativePath($rootPath, $parentPath)
  if ($relative -eq ".") { return $current }
  foreach ($segment in @($relative -split '[\\/]+')) {
    if (-not $segment -or $segment -in @(".", "..")) { throw "ConfigPath parent is invalid." }
    $current = Join-Path $current $segment
    if (Test-Path -LiteralPath $current -PathType Container) {
      $current = Assert-PrivateDirectoryAcl $current "Tunnel configuration parent directory"
    } elseif ($Create) {
      $current = New-PrivateDirectory $current
    } else {
      throw "Tunnel configuration directory was not found."
    }
  }
  return $current
}


function Convert-SecureValueToPlainText([Security.SecureString]$Value) {
  $pointer = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($Value)
  try {
    return [Runtime.InteropServices.Marshal]::PtrToStringBSTR($pointer)
  } finally {
    [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($pointer)
  }
}

function Write-PrivateTextFile([string]$Destination, [string]$Content) {
  $parent = New-PrivateDirectory (Split-Path $Destination -Parent)
  $target = [IO.Path]::GetFullPath((Join-Path $parent (Split-Path $Destination -Leaf)))
  $temporary = Join-Path $parent (".{0}.{1}.tmp" -f (Split-Path $Destination -Leaf), [Guid]::NewGuid().ToString("N"))
  try {
    $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
      $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Content)
      $stream.Write($bytes, 0, $bytes.Length)
      $stream.Flush($true)
    } finally {
      $stream.Dispose()
    }
    # Verify permissions before the same-directory rename. Do not report a
    # failed credential/configuration write after the commit has succeeded.
    Set-PrivateFileAcl $temporary
    [void](Assert-PrivateFileAcl $temporary "Temporary private file")
    [IO.File]::Move($temporary, $target, $true)
  } finally {
    if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary -Force }
  }
  return $target
}

function Assert-ApiKeyText([string]$Value) {
  if ([string]::IsNullOrWhiteSpace($Value) -or $Value.Length -gt 4096 -or $Value -match '[\x00-\x20\x7f]') {
    throw "Control-plane API key is empty or contains invalid characters."
  }
}

function Get-CredentialEntropy {
  return [Text.UTF8Encoding]::new($false).GetBytes("ForgeMCP tunnel credential version 1")
}

function Write-EncryptedApiKey([string]$CredentialPath, [Security.SecureString]$Provided) {
  if ($null -eq $Provided) {
    $Provided = Read-Host "Enter the tunnel runtime API key" -AsSecureString
  }
  $plainText = Convert-SecureValueToPlainText $Provided
  $plainBytes = $null
  $entropy = $null
  $protected = $null
  try {
    Assert-ApiKeyText $plainText
    $plainBytes = [Text.UTF8Encoding]::new($false).GetBytes($plainText)
    $entropy = Get-CredentialEntropy
    $protected = [Security.Cryptography.ProtectedData]::Protect(
      $plainBytes,
      $entropy,
      [Security.Cryptography.DataProtectionScope]::CurrentUser
    )
    $envelope = [ordered]@{
      version = $CredentialVersion
      protection = "dpapi-current-user"
      ciphertext = [Convert]::ToBase64String($protected)
    }
    return Write-PrivateTextFile $CredentialPath ($envelope | ConvertTo-Json -Compress)
  } finally {
    if ($null -ne $plainBytes) { [Array]::Clear($plainBytes, 0, $plainBytes.Length) }
    if ($null -ne $entropy) { [Array]::Clear($entropy, 0, $entropy.Length) }
    if ($null -ne $protected) { [Array]::Clear($protected, 0, $protected.Length) }
    $plainText = $null
  }
}

function Read-EncryptedApiKey([string]$CredentialPath) {
  [void](Assert-PrivateDirectoryAcl (Split-Path $CredentialPath -Parent) "Tunnel configuration directory")
  $credential = Assert-PrivateFileAcl $CredentialPath "Tunnel credential file"
  $size = (Get-Item -LiteralPath $credential).Length
  if ($size -lt 1 -or $size -gt 16KB) { throw "Tunnel credential file has an invalid size." }
  try {
    $envelope = (Get-Content -Raw -LiteralPath $credential) | ConvertFrom-Json -AsHashtable
  } catch {
    throw "Tunnel credential file is invalid."
  }
  if ($envelope -isnot [Collections.IDictionary]) { throw "Tunnel credential file is invalid." }
  Assert-ExactKeys $envelope @("version", "protection", "ciphertext") "Tunnel credential"
  if ($envelope.version -isnot [long] -or
      $envelope.version -ne $CredentialVersion -or
      $envelope.protection -isnot [string] -or
      $envelope.protection -cne "dpapi-current-user" -or
      $envelope.ciphertext -isnot [string] -or [string]::IsNullOrWhiteSpace([string]$envelope.ciphertext)) {
    throw "Tunnel credential file is unsupported."
  }
  $ciphertext = $null
  $entropy = $null
  $plainBytes = $null
  try {
    $ciphertext = [Convert]::FromBase64String([string]$envelope.ciphertext)
    $entropy = Get-CredentialEntropy
    $plainBytes = [Security.Cryptography.ProtectedData]::Unprotect(
      $ciphertext,
      $entropy,
      [Security.Cryptography.DataProtectionScope]::CurrentUser
    )
    $plainText = [Text.UTF8Encoding]::new($false, $true).GetString($plainBytes)
    Assert-ApiKeyText $plainText
    return $plainText
  } catch {
    throw "Tunnel credential could not be decrypted by the current Windows user."
  } finally {
    if ($null -ne $ciphertext) { [Array]::Clear($ciphertext, 0, $ciphertext.Length) }
    if ($null -ne $entropy) { [Array]::Clear($entropy, 0, $entropy.Length) }
    if ($null -ne $plainBytes) { [Array]::Clear($plainBytes, 0, $plainBytes.Length) }
  }
}

function Invoke-TunnelClient([string]$Executable, [string[]]$Arguments, [string]$Operation) {
  $global:LASTEXITCODE = 0
  & $Executable @Arguments
  if ($LASTEXITCODE -ne 0) {
    throw "$Operation failed with exit code $LASTEXITCODE."
  }
}

function Install-ManagedTunnelClient([string]$Source, [string]$ConfigDirectory, [string]$ExpectedHash) {
  $sourceItem = Get-Item -LiteralPath (Resolve-StrictFile $Source "tunnel-client source") -Force
  $extension = $sourceItem.Extension.ToLowerInvariant()
  if ($extension -ne ".exe" -or $ExpectedHash -notmatch '\A[a-f0-9]{64}\z' -or $sourceItem.Length -lt 1 -or $sourceItem.Length -gt 128MB) {
    throw "A compatible, verified tunnel-client executable is required."
  }
  $managedDirectory = New-PrivateDirectory (Join-Path $ConfigDirectory "client")
  foreach ($existingFile in @(Get-ChildItem -LiteralPath $managedDirectory -Force)) {
    if ($existingFile.PSIsContainer -or $existingFile.Name -notin @("tunnel-client.exe", "tunnel-client.ps1")) {
      throw "Managed tunnel-client directory contains an unexpected file."
    }
    [void](Assert-PrivateFileAcl $existingFile.FullName "Managed tunnel-client")
  }
  $destination = Join-Path $managedDirectory "tunnel-client$extension"
  $temporary = Join-Path $managedDirectory (".tunnel-client.{0}.tmp" -f [Guid]::NewGuid().ToString("N"))
  $backup = $null
  $activated = $false
  try {
    $sourceStream = [IO.File]::Open(
      $sourceItem.FullName,
      [IO.FileMode]::Open,
      [IO.FileAccess]::Read,
      [IO.FileShare]::Read
    )
    try {
      $destinationStream = [IO.File]::Open(
        $temporary,
        [IO.FileMode]::CreateNew,
        [IO.FileAccess]::Write,
        [IO.FileShare]::None
      )
      try {
        $sourceStream.CopyTo($destinationStream)
        $destinationStream.Flush($true)
      } finally {
        $destinationStream.Dispose()
      }
    } finally {
      $sourceStream.Dispose()
    }
    Set-PrivateFileAcl $temporary
    if ((Get-FileHash -LiteralPath $temporary -Algorithm SHA256).Hash -ine $ExpectedHash) {
      throw 'The client does not match the verified compatibility policy.'
    }
    if (Test-Path -LiteralPath $destination -PathType Leaf) {
      $backup = Join-Path $managedDirectory (".tunnel-client.{0}.backup" -f [Guid]::NewGuid().ToString("N"))
      [IO.File]::Move($destination, $backup)
    }
    [IO.File]::Move($temporary, $destination)
    $activated = $true
    [void](Assert-PrivateFileAcl $destination "Managed tunnel-client")
    return [pscustomobject]@{
      Path = $destination
      Sha256 = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
      Backup = $backup
      Other = @(
        Get-ChildItem -LiteralPath $managedDirectory -File -Force |
          Where-Object { $_.Name -in @("tunnel-client.exe", "tunnel-client.ps1") -and $_.FullName -ine $destination } |
          ForEach-Object FullName
      )
    }
  } catch {
    if (Test-Path -LiteralPath $temporary -PathType Leaf) { Remove-Item -LiteralPath $temporary -Force }
    if ($null -ne $backup -and (Test-Path -LiteralPath $backup -PathType Leaf)) {
      [IO.File]::Move($backup, $destination, $activated)
    } elseif ($activated) {
      [IO.File]::Delete($destination)
    }
    throw
  }
}

function Undo-ManagedTunnelClient([object]$Change) {
  if ($null -eq $Change) { return }
  if ($null -ne $Change.Backup) {
    [IO.File]::Move([string]$Change.Backup, [string]$Change.Path, $true)
  } else {
    [IO.File]::Delete([string]$Change.Path)
  }
}

function Repair-ManagedTunnelClientDirectory(
  [string]$ConfiguredPath,
  [string]$ExpectedSha256,
  [string]$ManagedDirectory
) {
  $configuredFullPath = [IO.Path]::GetFullPath($ConfiguredPath)
  $managedFullPath = Assert-PrivateDirectoryAcl $ManagedDirectory "Managed tunnel-client directory"
  if ((Get-ComparablePath (Split-Path $configuredFullPath -Parent)) -ne (Get-ComparablePath $managedFullPath) -or
      (Split-Path $configuredFullPath -Leaf) -notin @("tunnel-client.exe", "tunnel-client.ps1")) {
    throw "Tunnel launcher connection is not bound to its private managed tunnel-client copy."
  }

  if ($ExpectedSha256 -notmatch '^[a-f0-9]{64}$') {
    throw "Managed tunnel-client identity changed."
  }
  $entries = @(Get-ChildItem -LiteralPath $managedFullPath -Force)
  foreach ($entry in $entries) {
    if ($entry.PSIsContainer -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
      throw "Managed tunnel-client directory contains an unexpected file."
    }
    [void](Assert-PrivateFileAcl $entry.FullName "Managed tunnel-client file")
    if ([ForgeMcp.AdapterFileIdentity]::GetLinkCount($entry.FullName) -ne 1) {
      throw "Managed tunnel-client files must be single-link files."
    }
    $isConfigured = (Get-ComparablePath $entry.FullName) -eq (Get-ComparablePath $configuredFullPath)
    $isInactiveCanonical = -not $isConfigured -and $entry.Name -in @("tunnel-client.exe", "tunnel-client.ps1")
    $isRecoverableTransactionFile = -not $isConfigured -and
      $entry.Name -match '^\.tunnel-client\.[a-f0-9]{32}\.(?:backup|tmp)$'
    if (-not $isConfigured -and -not $isInactiveCanonical -and -not $isRecoverableTransactionFile) {
      throw "Managed tunnel-client directory contains an unexpected file."
    }
  }

  $configuredEntry = @($entries | Where-Object {
      (Get-ComparablePath $_.FullName) -eq (Get-ComparablePath $configuredFullPath)
    })
  $configuredMatches = $configuredEntry.Count -eq 1 -and
    (Get-FileHash -LiteralPath $configuredEntry[0].FullName -Algorithm SHA256).Hash.ToLowerInvariant() -ceq $ExpectedSha256
  if (-not $configuredMatches) {
    $matchingBackups = @($entries | Where-Object {
        $_.Name -match '^\.tunnel-client\.[a-f0-9]{32}\.backup$' -and
        (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() -ceq $ExpectedSha256
      })
    if ($matchingBackups.Count -ne 1) {
      throw "Managed tunnel-client identity changed."
    }
    try {
      if ($configuredEntry.Count -eq 1) {
        Remove-Item -LiteralPath $configuredEntry[0].FullName -Force
      }
      [IO.File]::Move($matchingBackups[0].FullName, $configuredFullPath)
      Set-PrivateFileAcl $configuredFullPath
    } catch {
      throw "Managed tunnel-client transaction recovery failed. Stop any process using the managed client, then rerun the launcher."
    }
    $entries = @(Get-ChildItem -LiteralPath $managedFullPath -Force)
  }

  foreach ($entry in $entries) {
    if ((Get-ComparablePath $entry.FullName) -eq (Get-ComparablePath $configuredFullPath)) {
      continue
    }
    try {
      Remove-Item -LiteralPath $entry.FullName -Force
    } catch {
      throw "Managed tunnel-client finalization is incomplete. Stop any process using the managed client, then rerun the launcher to retry cleanup."
    }
  }
}

function Complete-ManagedTunnelClient([object]$Change) {
  if ($null -eq $Change) { return }
  if ($env:FORGEMCP_LAUNCHER_FAIL_CLIENT_FINALIZE -ceq "1") {
    throw "Simulated managed tunnel-client finalization failure. The committed configuration remains recoverable on the next launcher invocation."
  }
  try {
    if ($null -ne $Change.Backup -and (Test-Path -LiteralPath ([string]$Change.Backup) -PathType Leaf)) {
      Remove-Item -LiteralPath ([string]$Change.Backup) -Force
    }
    foreach ($oldPath in @($Change.Other)) {
      if (Test-Path -LiteralPath $oldPath -PathType Leaf) {
        [void](Assert-PrivateFileAcl $oldPath "Previous managed tunnel-client")
        Remove-Item -LiteralPath $oldPath -Force
      }
    }
  } catch {
    throw "Managed tunnel-client finalization is incomplete, but the committed configuration remains recoverable. Rerun the launcher after stopping any process using the managed client."
  }
}

function Get-ExistingTunnelProfiles([string]$Executable, [string]$ProfileDirectory) {
  $output = (& $Executable profiles list --profile-dir $ProfileDirectory --json 2>&1) -join [Environment]::NewLine
  if ($LASTEXITCODE -ne 0) {
    throw "tunnel-client profiles list failed with exit code $LASTEXITCODE."
  }
  try {
    $profiles = $output | ConvertFrom-Json
  } catch {
    throw "tunnel-client profiles list returned invalid JSON."
  }
  $names = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($profile in @($profiles)) {
    if ($null -eq $profile -or [string]::IsNullOrWhiteSpace([string]$profile.name)) {
      throw "tunnel-client profiles list returned an invalid profile entry."
    }
    [void]$names.Add([string]$profile.name)
  }
  return ,$names
}

function Convert-ToCommandPath([string]$Value) {
  return [IO.Path]::GetFullPath($Value).Replace('\', '/')
}

function New-ForgeMcpCommand([string]$AdapterCommand) {
  $adapterCommandValue = Convert-ToCommandPath $AdapterCommand
  $pwshValue = Convert-ToCommandPath (Join-Path $PSHOME "pwsh.exe")
  return "`"$pwshValue`" -NoLogo -NoProfile -NonInteractive -File `"$adapterCommandValue`""
}

function Normalize-ProxyUrl([string]$Value) {
  if ([string]::IsNullOrWhiteSpace($Value)) { return "" }
  $uri = $null
  if ($Value -notmatch '\Ahttps?://[^/\\@?#\s]+/?\z' -or
      -not [Uri]::TryCreate($Value, [UriKind]::Absolute, [ref]$uri) -or
      $uri.Port -le 0 -or
      ($uri.Scheme -ne "http" -and $uri.Scheme -ne "https") -or
      -not [string]::IsNullOrEmpty($uri.UserInfo) -or
      $uri.AbsolutePath -ne "/" -or
      -not [string]::IsNullOrEmpty($uri.Query) -or
      -not [string]::IsNullOrEmpty($uri.Fragment)) {
    throw "ProxyUrl must be an exact HTTP(S) proxy origin without credentials, path, query, or fragment."
  }
  return $uri.GetLeftPart([UriPartial]::Authority)
}

function Resolve-WindowsProxy([uri]$Target, [string]$Servers, [string]$Bypass) {
  if (!$Servers) { return "" }
  foreach ($entry in $Bypass -split '[;\s]+') {
    if (!$entry -or $entry -eq '<local>') { continue }
    $pattern = $entry -replace '^https://',''
    if ($Target.Host -like $pattern -or "$($Target.Host):$($Target.Port)" -like $pattern) { return "" }
  }
  # Windows can return a single host:port, or separate targets such as
  # http=one:80;https=two:8080. The HTTPS target commonly uses HTTP CONNECT.
  $server = ""
  foreach ($entry in $Servers -split '[;\s]+') {
    if ($entry -match '^https=(.+)$') { $server = $Matches[1]; break }
    if ($entry -and !$entry.Contains('=') -and !$server) { $server = $entry }
  }
  if (!$server) {
    if ($Servers -match '^(?:\s*(?:http|ftp)=[^;\s]+[;\s]*)+$') { return "" }
    throw "Windows returned an unsupported proxy for HTTPS."
  }
  if (!$server.Contains('://')) { $server = "http://$server" }
  return Normalize-ProxyUrl $server
}

function Resolve-TunnelProxy([Collections.IDictionary]$Connection) {
  if ($Connection.proxyMode -eq 'manual') { return $Connection.proxyUrl }
  if ($Connection.proxyMode -eq 'direct') { return "" }
  $target = [uri]'https://api.openai.com/'
  $settings = [ForgeMcp.TunnelSystemProxy]::Resolve($target.AbsoluteUri)
  return Resolve-WindowsProxy $target $settings[0] $settings[1]
}

function Assert-ProxyMode([string]$Mode, [string]$Url) {
  if ($Mode -cnotin @("system","direct","manual") -or (($Mode -eq 'manual') -ne [bool]$Url)) {
    throw "A proxy address is required only in manual mode."
  }
}

function Write-LauncherConfig([string]$Destination, [Collections.IDictionary]$Configuration) {
  $json = $Configuration | ConvertTo-Json -Depth 6
  return Write-PrivateTextFile $Destination $json
}

function Read-LauncherConfig([string]$Value, [switch]$ForReplacement) {
  [void](Assert-PrivateDirectoryAcl (Split-Path ([IO.Path]::GetFullPath($Value)) -Parent) "Tunnel launcher configuration directory")
  $pathValue = Assert-PrivateFileAcl $Value "Tunnel launcher configuration"
  if ((Get-Item -LiteralPath $pathValue).Length -gt 64KB) { throw "Tunnel launcher configuration is too large." }
  $content = [IO.File]::ReadAllText($pathValue)
  try { return ConvertFrom-LauncherConfig $content }
  catch {
    # Only an explicit replacement may discard an unrecognized schema. ACL,
    # path, size and read errors above must still fail closed.
    if ($ForReplacement) { return $null }
    throw
  }
}

function ConvertFrom-LauncherConfig([string]$Content) {
  try {
    $configuration = $Content | ConvertFrom-Json -AsHashtable
  } catch {
    throw "Tunnel launcher configuration is not valid JSON."
  }
  if ($configuration -isnot [Collections.IDictionary]) { throw "Tunnel launcher configuration is invalid." }
  if (-not $configuration.Contains("version") -or
      $configuration.version -isnot [long] -or
      $configuration.version -notin @(7,$ConfigVersion)) {
    throw "Tunnel launcher configuration version is unsupported. Configure the single-gateway adapter once; older per-project configurations are not migrated."
  }
  Assert-ExactKeys $configuration $ExpectedConfigKeys "Tunnel launcher configuration"
  if ($configuration.connection -isnot [Collections.IDictionary]) {
    throw "Tunnel launcher connection is invalid."
  }
  if ($configuration.version -eq 7) {
    Assert-ExactKeys $configuration.connection $LegacyConnectionKeys "Tunnel launcher connection"
    $configuration.connection['proxyMode'] = if ($configuration.connection.proxyUrl) { "manual" } else { "direct" }
    $configuration.version = $ConfigVersion
  }
  Assert-ExactKeys $configuration.connection $ExpectedConnectionKeys "Tunnel launcher connection"
  foreach ($field in $ExpectedConnectionKeys) {
    if ($configuration.connection[$field] -isnot [string]) {
      throw "Tunnel launcher connection field $field is invalid."
    }
  }
  if ([string]$configuration.connection.gatewayProfile -cne $GatewayProfile) {
    throw "Tunnel launcher gateway profile is invalid."
  }
  return $configuration
}

function Resolve-ConfiguredConnection([Collections.IDictionary]$Configuration, [string]$ConfigurationPath) {
  $connection = $Configuration.connection
  $configFullPath = Assert-SafeConfigLocation $ConfigurationPath
  $configDirectory = Assert-PrivateDirectoryAcl (Split-Path $configFullPath -Parent) "Tunnel configuration directory"
  $expectedCredential = [IO.Path]::GetFullPath((Join-Path $configDirectory "control-plane-api-key.dpapi"))
  $expectedProfiles = [IO.Path]::GetFullPath((Join-Path $configDirectory "profiles"))
  if ((Get-ComparablePath ([string]$connection.credentialFile)) -ne (Get-ComparablePath $expectedCredential) -or
      (Get-ComparablePath ([string]$connection.profileDirectory)) -ne (Get-ComparablePath $expectedProfiles)) {
    throw "Tunnel launcher connection contains an invalid managed path."
  }
  [void](Assert-PrivateFileAcl $expectedCredential "Tunnel credential file")
  [void](Assert-PrivateDirectoryAcl $expectedProfiles "Tunnel profile directory")
  $tunnelClient = [IO.Path]::GetFullPath([string]$connection.tunnelClientPath)
  $managedClientDirectory = [IO.Path]::GetFullPath((Join-Path $configDirectory "client"))
  $expectedClientNames = @("tunnel-client.exe", "tunnel-client.ps1")
  if ((Get-ComparablePath (Split-Path $tunnelClient -Parent)) -ne (Get-ComparablePath $managedClientDirectory) -or
      (Split-Path $tunnelClient -Leaf) -notin $expectedClientNames) {
    throw "Tunnel launcher connection is not bound to its private managed tunnel-client copy."
  }
  [void](Assert-PrivateDirectoryAcl $managedClientDirectory "Managed tunnel-client directory")
  Repair-ManagedTunnelClientDirectory $tunnelClient ([string]$connection.tunnelClientSha256) $managedClientDirectory
  $tunnelClient = Resolve-StrictFile $tunnelClient "tunnel-client"
  [void](Assert-PrivateFileAcl $tunnelClient "Managed tunnel-client")
  $managedEntries = @(Get-ChildItem -LiteralPath $managedClientDirectory -Force)
  if ($managedEntries.Count -ne 1 -or $managedEntries[0].PSIsContainer -or
      $managedEntries[0].FullName -ine $tunnelClient -or
      [ForgeMcp.AdapterFileIdentity]::GetLinkCount($tunnelClient) -ne 1 -or
      [string]$connection.tunnelClientSha256 -notmatch '^[a-f0-9]{64}$' -or
      (Get-FileHash -LiteralPath $tunnelClient -Algorithm SHA256).Hash.ToLowerInvariant() -cne [string]$connection.tunnelClientSha256) {
    throw "Managed tunnel-client identity changed."
  }
  Assert-TunnelId ([string]$connection.tunnelId)
  $proxy = Normalize-ProxyUrl ([string]$connection.proxyUrl)
  Assert-ProxyMode $connection.proxyMode $proxy
  if ([string]$connection.gatewayProfile -cne $GatewayProfile) {
    throw "Tunnel launcher gateway profile is invalid."
  }
  return [ordered]@{
    configPath = $configFullPath
    configDirectory = $configDirectory
    credentialFile = $expectedCredential
    profileDirectory = $expectedProfiles
    tunnelClient = $tunnelClient
    tunnelId = [string]$connection.tunnelId
    proxyMode = $connection.proxyMode
    proxyUrl = $proxy
    gatewayProfile = $GatewayProfile
  }
}

function Remove-ManagedProfileDirectory([string]$Value, [string]$ConfigDirectory, [string]$ExpectedPrefix) {
  $fullPath = [IO.Path]::GetFullPath($Value)
  if ((Get-ComparablePath (Split-Path $fullPath -Parent)) -ne (Get-ComparablePath $ConfigDirectory) -or
      (Split-Path $fullPath -Leaf) -notmatch ("^" + [Regex]::Escape($ExpectedPrefix) + "[a-f0-9]{32}$")) {
    throw "Managed profile cleanup target is invalid."
  }
  if (Test-Path -LiteralPath $fullPath -PathType Container) {
    Assert-NoReparseChain $fullPath "Managed profile cleanup target"
    Remove-Item -LiteralPath $fullPath -Recurse -Force
  }
}

function Write-ManagedConfiguration(
  [string]$ConfigurationPath,
  [Collections.IDictionary]$Configuration,
  [string]$TunnelClient,
  [string]$ProfileDirectory,
  [scriptblock]$CommitAction = $null
) {
  $configDirectory = Assert-PrivateDirectoryAcl (Split-Path $ConfigurationPath -Parent) "Tunnel configuration directory"
  $profileFullPath = [IO.Path]::GetFullPath($ProfileDirectory)
  if ((Get-ComparablePath (Split-Path $profileFullPath -Parent)) -ne (Get-ComparablePath $configDirectory) -or
      (Split-Path $profileFullPath -Leaf) -cne "profiles") {
    throw "Managed tunnel profile directory is invalid."
  }
  $operationId = [Guid]::NewGuid().ToString("N")
  $staging = Join-Path $configDirectory "profiles.staging.$operationId"
  $backup = Join-Path $configDirectory "profiles.backup.$operationId"
  [void](New-PrivateDirectory $staging)
  $savedConfigurationEnvironment = $null
  $swapped = $false
  $hadProfiles = Test-Path -LiteralPath $profileFullPath -PathType Container
  $hadConfiguration = Test-Path -LiteralPath $ConfigurationPath -PathType Leaf
  $previousConfiguration = if ($hadConfiguration) { Get-Content -LiteralPath $ConfigurationPath -Raw } else { $null }
  try {
    $savedConfigurationEnvironment = Save-ManagedEnvironment
    $profile = [string]$Configuration.connection.gatewayProfile
    $arguments = @(
      "init",
      "--profile-dir", $staging,
      "--sample", "sample_mcp_stdio_local",
      "--profile", $profile,
      "--tunnel-id", [string]$Configuration.connection.tunnelId,
      "--control-plane-api-key-ref", "env:CONTROL_PLANE_API_KEY",
      "--health-listen-addr", "127.0.0.1:0",
      "--mcp-command", (New-ForgeMcpCommand (Get-CoreAdapterCommand))
    )
    Invoke-TunnelClient -Executable $TunnelClient -Arguments $arguments -Operation "Creating tunnel profile $profile"
    $profileNames = Get-ExistingTunnelProfiles $TunnelClient $staging
    if ($profileNames.Count -ne 1 -or -not $profileNames.Contains($profile)) {
      throw "Tunnel profile staging did not contain exactly the ForgeMCP gateway profile."
    }
    foreach ($profileFile in @(Get-ChildItem -LiteralPath $staging -File -Force)) {
      Set-PrivateFileAcl $profileFile.FullName
    }
  } catch {
    $generationError = $_
    $generationRollbackFailures = [Collections.Generic.List[string]]::new()
    if (Test-Path -LiteralPath $staging -PathType Container) {
      try { Remove-ManagedProfileDirectory $staging $configDirectory "profiles.staging." } catch {
        $generationRollbackFailures.Add("staging profile cleanup")
      }
    }
    if ($generationRollbackFailures.Count -ne 0) {
      throw "$($generationError.Exception.Message) Rollback also failed for: $($generationRollbackFailures -join ', ')."
    }
    throw $generationError
  } finally {
    if ($null -ne $savedConfigurationEnvironment) {
      Restore-ManagedEnvironment $savedConfigurationEnvironment
    }
  }

  try {
    if ($hadProfiles) {
      [void](Assert-PrivateDirectoryAcl $profileFullPath "Tunnel profile directory")
      [IO.Directory]::Move($profileFullPath, $backup)
    }
    [IO.Directory]::Move($staging, $profileFullPath)
    $swapped = $true
    [void](Assert-PrivateDirectoryAcl $profileFullPath "Tunnel profile directory")
    [void](Write-LauncherConfig $ConfigurationPath $Configuration)
    if ($null -ne $CommitAction) { & $CommitAction }
  } catch {
    $writeError = $_
    $rollbackFailures = [Collections.Generic.List[string]]::new()
    $failed = Join-Path $configDirectory "profiles.failed.$operationId"
    if ($swapped -and (Test-Path -LiteralPath $profileFullPath -PathType Container)) {
      try { [IO.Directory]::Move($profileFullPath, $failed) } catch {
        $rollbackFailures.Add("new profile isolation")
      }
    }
    if (Test-Path -LiteralPath $backup -PathType Container) {
      if (Test-Path -LiteralPath $profileFullPath) {
        $rollbackFailures.Add("previous profile restoration because the target remained occupied")
      } else {
        try { [IO.Directory]::Move($backup, $profileFullPath) } catch {
          $rollbackFailures.Add("previous profile restoration")
        }
      }
    }
    if ($hadConfiguration) {
      try { [void](Write-PrivateTextFile $ConfigurationPath $previousConfiguration) } catch {
        $rollbackFailures.Add("previous configuration restoration")
      }
    } elseif (Test-Path -LiteralPath $ConfigurationPath -PathType Leaf) {
      try { Remove-Item -LiteralPath $ConfigurationPath -Force } catch {
        $rollbackFailures.Add("new configuration cleanup")
      }
    }
    if (Test-Path -LiteralPath $failed -PathType Container) {
      try { Remove-ManagedProfileDirectory $failed $configDirectory "profiles.failed." } catch {
        $rollbackFailures.Add("failed profile cleanup")
      }
    }
    if ($rollbackFailures.Count -ne 0) {
      throw "$($writeError.Exception.Message) Rollback also failed for: $($rollbackFailures -join ', ')."
    }
    throw $writeError
  } finally {
    if (Test-Path -LiteralPath $staging -PathType Container) {
      try { Remove-ManagedProfileDirectory $staging $configDirectory "profiles.staging." } catch {
        Write-Warning "Managed profile staging cleanup could not be completed."
      }
    }
  }
  if (Test-Path -LiteralPath $backup -PathType Container) {
    try {
      Remove-ManagedProfileDirectory $backup $configDirectory "profiles.backup."
    } catch {
      Write-Warning "The previous managed profile directory could not be removed: $($_.Exception.Message)"
    }
  }
}

function Save-ConnectionEdit([Collections.IDictionary]$Config, [Collections.IDictionary]$Current) {
  # Reuse the verified managed client. Only a new tunnel ID needs a new
  # profile. A proxy-only edit never reads or rewrites the DPAPI envelope.
  $changedProxy = $Current.proxyMode -cne $ProxyMode -or $Current.proxyUrl -cne $proxy
  $Config.connection.proxyMode = $ProxyMode
  $Config.connection.proxyUrl = $proxy
  if ($Current.tunnelId -cne $TunnelId) {
    $Config.connection.tunnelId = $TunnelId
    Write-ManagedConfiguration $Current.configPath $Config $Current.tunnelClient $Current.profileDirectory {
      if (!$KeepApiKey) { [void](Write-EncryptedApiKey $Current.credentialFile $ControlPlaneApiKey) }
    }
    return
  }
  if ($changedProxy) {
    $previous = [IO.File]::ReadAllText($Current.configPath)
    [void](Write-LauncherConfig $Current.configPath $Config)
  }
  if (!$KeepApiKey) {
    try { [void](Write-EncryptedApiKey $Current.credentialFile $ControlPlaneApiKey) }
    catch {
      if ($changedProxy) { [void](Write-PrivateTextFile $Current.configPath $previous) }
      throw
    }
  }
}

function Save-ManagedEnvironment {
  $saved = [ordered]@{}
  foreach ($name in $ManagedEnvironmentNames) {
    $value = [Environment]::GetEnvironmentVariable($name, [EnvironmentVariableTarget]::Process)
    $saved[$name] = [ordered]@{ exists = $null -ne $value; value = $value }
    Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue
  }
  return $saved
}

function Restore-ManagedEnvironment([Collections.IDictionary]$Saved) {
  foreach ($name in $ManagedEnvironmentNames) {
    $entry = $Saved[$name]
    $value = if ($entry.exists) { [string]$entry.value } else { $null }
    [Environment]::SetEnvironmentVariable($name, $value, [EnvironmentVariableTarget]::Process)
  }
}

function Open-LauncherLock([string]$ConfigDirectory, [string]$Operation) {
  $directory = Assert-PrivateDirectoryAcl $ConfigDirectory "Tunnel configuration directory"
  $pathValue = Join-Path $directory "launcher.lock"
  if (Test-Path -LiteralPath $pathValue -PathType Leaf) {
    [void](Assert-PrivateFileAcl $pathValue "Tunnel launcher lock file")
  } else {
    [void](Write-PrivateTextFile $pathValue "")
  }
  try {
    $stream = [IO.File]::Open($pathValue, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::Read)
  } catch [IO.IOException] {
    $active = ""
    try { $active = (Get-Content -Raw -LiteralPath $pathValue).Trim() } catch { }
    if ($active) { throw "Another ForgeMCP tunnel launcher operation is active. $active" }
    throw "Another ForgeMCP tunnel launcher operation is active."
  }
  try {
    $metadata = [Text.UTF8Encoding]::new($false).GetBytes("pid=$PID operation=$Operation`n")
    $stream.SetLength(0)
    $stream.Write($metadata, 0, $metadata.Length)
    $stream.Flush($true)
    return $stream
  } catch {
    $stream.Dispose()
    throw
  }
}

if (-not $IsWindows) {
  throw "The ForgeMCP tunnel launcher is Windows-only."
}

[void](Get-CoreAdapterCommand)
$configFullPath = Assert-SafeConfigLocation $ConfigPath
$configDirectoryPath = [IO.Path]::GetFullPath((Split-Path $configFullPath -Parent)).TrimEnd('\', '/')
$canonicalTunnelRoot = Get-CanonicalTunnelRoot
if (Test-Path -LiteralPath $canonicalTunnelRoot -PathType Container) {
  $canonicalTunnelRoot = Assert-PrivateDirectoryAcl $canonicalTunnelRoot "ForgeMCP Tunnel adapter state directory"
} else {
  $canonicalTunnelRoot = New-PrivateDirectory $canonicalTunnelRoot
}
$configDirectoryPath = Resolve-PrivateConfigDirectoryChain `
  $configDirectoryPath `
  $canonicalTunnelRoot `
  ($PSCmdlet.ParameterSetName -eq "ConfigureConnection")
$launcherStateDirectory = $canonicalTunnelRoot

if ($PSCmdlet.ParameterSetName -eq "ConfigureConnection") {
  Assert-TunnelId $TunnelId
  if ($KeepApiKey -and (!$ExpectedConfigHash -or $ReadKeyFromStdin -or $null -ne $ControlPlaneApiKey)) {
    throw "Only an edit of the current connection may retain its credential."
  }
  if (!$ExpectedConfigHash -and !$TunnelClientPath) { throw "A verified client is required for setup." }
  if ($ReadKeyFromStdin) {
    if ($null -ne $ControlPlaneApiKey) { throw "Specify only one credential source." }
    $inputKey = [Console]::ReadLine()
    try {
      Assert-ApiKeyText $inputKey
      $ControlPlaneApiKey = ConvertTo-SecureString -String $inputKey -AsPlainText -Force
    } finally { $inputKey = $null }
  }
  $proxy = Normalize-ProxyUrl $ProxyUrl
  if (!$ProxyMode) { $ProxyMode = if ($proxy) { "manual" } else { "system" } }
  $ProxyMode = $ProxyMode.ToLowerInvariant()
  Assert-ProxyMode $ProxyMode $proxy
  if ($TunnelClientPath) {
    $tunnelClientSource = Resolve-StrictFile $TunnelClientPath "tunnel-client source"
    if (Test-PathWithin $tunnelClientSource $configDirectoryPath) {
      throw "tunnel-client source must remain outside the Tunnel configuration root."
    }
  }

  $configExists = Test-Path -LiteralPath $configFullPath -PathType Leaf
  if ($configExists) {
    $configDirectory = Assert-PrivateDirectoryAcl $configDirectoryPath "Tunnel configuration directory"
  } else {
    $configDirectory = New-PrivateDirectory $configDirectoryPath
  }
  $lock = Open-LauncherLock $launcherStateDirectory "configure-connection"
  try {
    $configExists = Test-Path -LiteralPath $configFullPath -PathType Leaf
    if ($configExists -and -not $Force) {
      throw "Tunnel launcher configuration already exists. Use -ConfigureConnection -Force to replace it with the single-gateway configuration."
    }
    if ($configExists) {
      [void](Assert-PrivateFileAcl $configFullPath "Tunnel launcher configuration")
    }
    $credentialFile = [IO.Path]::GetFullPath((Join-Path $configDirectory "control-plane-api-key.dpapi"))
    $profileDirectory = [IO.Path]::GetFullPath((Join-Path $configDirectory "profiles"))
    if (Test-Path -LiteralPath $credentialFile -PathType Leaf) {
      [void](Assert-PrivateFileAcl $credentialFile "Tunnel credential file")
    }
    if (Test-Path -LiteralPath $profileDirectory -PathType Container) {
      [void](Assert-PrivateDirectoryAcl $profileDirectory "Tunnel profile directory")
    }
    # Prepare the client and profiles before committing a replacement key.
    . (Join-Path $PSScriptRoot 'client-updates.ps1')
    if ($ExpectedConfigHash) {
      if (!$configExists -or (Get-FileHash -LiteralPath $configFullPath).Hash -ine $ExpectedConfigHash) {
        throw "The connection changed. Reload the settings before saving."
      }
      $existing = Read-LauncherConfig $configFullPath
      $current = Resolve-ConfiguredConnection $existing $configFullPath
      $lease = Open-ApprovedClient $existing $current
      try {
        if (!$TunnelClientPath) {
          Save-ConnectionEdit $existing $current
          return
        }
      } finally { $lease.Dispose() }
    }
    $policy = Read-ClientPolicy
    $expectedHash = $policy.baseline.clientSha256
    if ($configExists) {
      $existing = Read-LauncherConfig $configFullPath -ForReplacement
      if ($existing -and $policy.endpoint -and $existing.connection.tunnelClientSha256 -ine $expectedHash) {
        $installedHash = $existing.connection.tunnelClientSha256
        $cache = New-PrivateDirectory (Join-Path $configDirectory 'client-cache')
        $authorized = Get-ClientReleases $policy $cache -InstalledHash $installedHash
        $active = $authorized | Where-Object clientSha256 -EQ $installedHash | Select-Object -First 1
        if ($active -and [version]$active.version -gt [version]$policy.baseline.version) {
          # Changing credentials or proxy settings must not undo a signed update.
          $tunnelClientSource = (Resolve-ConfiguredConnection $existing $configFullPath).tunnelClient
          $expectedHash = $installedHash
        }
      }
    }
    $clientChange = Install-ManagedTunnelClient $tunnelClientSource $configDirectory $expectedHash
    $configuration = [ordered]@{
      version = $ConfigVersion
      connection = [ordered]@{
        tunnelClientPath = [string]$clientChange.Path
        tunnelClientSha256 = [string]$clientChange.Sha256
        tunnelId = $TunnelId
        proxyMode = $ProxyMode
        proxyUrl = $proxy
        credentialFile = [IO.Path]::GetFullPath($credentialFile)
        profileDirectory = [IO.Path]::GetFullPath($profileDirectory)
        gatewayProfile = $GatewayProfile
      }
    }
    try {
      if ($clientChange.Sha256 -ine $expectedHash) { throw 'The managed client changed during configuration.' }
      Write-ManagedConfiguration $configFullPath $configuration ([string]$clientChange.Path) $profileDirectory {
        if (!$KeepApiKey) { [void](Write-EncryptedApiKey $credentialFile $ControlPlaneApiKey) }
      }
    } catch {
      $configurationError = $_
      try { Undo-ManagedTunnelClient $clientChange } catch {
        throw "$($configurationError.Exception.Message) Managed tunnel-client rollback also failed."
      }
      throw $configurationError
    }
    Complete-ManagedTunnelClient $clientChange
    Write-Host "ForgeMCP tunnel adapter connection configured."
    Write-Host "Configuration: $configFullPath"
    Write-Host "Core bridge: $(Get-CoreAdapterCommand)"
    $adapterLauncher = $PSCommandPath.Replace("'", "''")
    Write-Host "Register projects with ForgeMCP Core, then start: & '$adapterLauncher'"
  } finally {
    $lock.Dispose()
  }
  return
}

$configDirectory = Assert-PrivateDirectoryAcl $configDirectoryPath "Tunnel configuration directory"
$operation = $PSCmdlet.ParameterSetName.ToLowerInvariant()
$lock = Open-LauncherLock $launcherStateDirectory $operation
$clientLease = $null
try {
  $maintenance = $PSCmdlet.ParameterSetName -in @("CheckClientUpdate","ClientStatus","ConnectionSettings","UpdateClient","RollbackClient")
  try {
    $configuration = Read-LauncherConfig $configFullPath
    $connection = Resolve-ConfiguredConnection $configuration $configFullPath
    . (Join-Path $PSScriptRoot 'client-updates.ps1')
    if (!$maintenance) { $clientLease = Open-ApprovedClient $configuration $connection }
  } catch {
    if (!$maintenance) { [Console]::Out.WriteLine('FORGEMCP_TUNNEL_CLIENT_REJECTED') }
    throw
  }
  if ($maintenance) {
    Invoke-ClientMaintenance $PSCmdlet.ParameterSetName $configuration $connection $ExpectedVersion
    return
  }

  if ($PSCmdlet.ParameterSetName -eq "RotateApiKey") {
    [void](Write-EncryptedApiKey ([string]$connection.credentialFile) $ControlPlaneApiKey)
    Write-Host "Control-plane API key rotated. The gateway profile was not rewritten."
    return
  }

  try { $effectiveProxy = Resolve-TunnelProxy $connection }
  catch {
    [Console]::Out.WriteLine('FORGEMCP_TUNNEL_PROXY_REJECTED')
    throw "Unable to resolve the Windows HTTPS proxy. Check system settings or select a manual HTTP(S) proxy."
  }
  $apiKey = Read-EncryptedApiKey ([string]$connection.credentialFile)
  $savedEnvironment = $null
  try {
    $savedEnvironment = Save-ManagedEnvironment
    [Environment]::SetEnvironmentVariable("CONTROL_PLANE_API_KEY", $apiKey, [EnvironmentVariableTarget]::Process)
    $apiKey = $null

    $profile = [string]$connection.gatewayProfile
    Write-Host "Starting the ForgeMCP multi-project gateway."
    $clientArguments = @("--profile-dir", $connection.profileDirectory, "--profile", $profile)
    if ($effectiveProxy) { $clientArguments += @("--control-plane.http-proxy",$effectiveProxy) }
    try {
      Invoke-TunnelClient -Executable $connection.tunnelClient -Arguments (@("doctor","--explain") + $clientArguments) -Operation "tunnel-client doctor"
      # Fixed signals only. The panel does not retain raw client diagnostics.
      [Console]::Out.WriteLine('FORGEMCP_TUNNEL_PREFLIGHT_OK')
      Invoke-TunnelClient -Executable $connection.tunnelClient -Arguments (@("run") + $clientArguments) -Operation "tunnel-client run"
    } catch {
      if ($effectiveProxy) { [Console]::Out.WriteLine('FORGEMCP_TUNNEL_PROXY_CONNECTION_FAILED') }
      throw
    }
  } finally {
    $apiKey = $null
    if ($null -ne $savedEnvironment) {
      Restore-ManagedEnvironment $savedEnvironment
    }
  }
} finally {
  if ($null -ne $clientLease) { $clientLease.Dispose() }
  $lock.Dispose()
}

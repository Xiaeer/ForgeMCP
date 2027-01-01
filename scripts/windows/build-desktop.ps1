#Requires -Version 7.0
[CmdletBinding()]
param(
  [switch]$SkipRustBuild,
  [switch]$TestOnly,
  [switch]$TestPanel,
  [switch]$TestPanelBindings,
  [switch]$TestTunnelSettings,
  [string]$TestClientArchive,
  [switch]$TestClientDownload,
  [string]$TestPowerShellArchive,
  [switch]$TestPowerShellDownload
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if (-not $IsWindows -or -not [Environment]::Is64BitOperatingSystem) { throw 'ForgeMCP Desktop requires Windows x64.' }
if ($TestClientArchive -and $TestClientDownload) { throw 'Choose one source for the client test.' }
if ($TestClientArchive -or $TestClientDownload -or $TestPanelBindings) { $TestPanel = $true }
if ($TestTunnelSettings -and (!$TestClientArchive -or $TestPowerShellArchive -or $TestPowerShellDownload)) {
  throw 'Use -TestTunnelSettings with a local -TestClientArchive and PowerShell 7.'
}
if ($TestPanelBindings -and ($TestClientArchive -or $TestClientDownload -or $TestPowerShellArchive -or $TestPowerShellDownload)) { throw 'Run the focused binding test separately from client archive tests.' }
if ($TestPowerShellArchive -and $TestPowerShellDownload) { throw 'Choose one PowerShell source.' }
if (($TestPowerShellArchive -or $TestPowerShellDownload) -and -not ($TestClientArchive -or $TestClientDownload)) {
  throw 'The portable PowerShell test also requires a test tunnel client.'
}
$source = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$ui = Join-Path $source 'desktop\windows'
$release = Join-Path $source 'target\release'
$adapter = Join-Path $source 'adapters\tunnel'
$build = Join-Path $source 'target\desktop'
$output = Join-Path $source 'dist'
$fx = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319'
$compiler = Join-Path $fx 'csc.exe'

# Remap host paths at compile time. The target-specific array is merged
# with .cargo/config.toml so the x64 static CRT flag stays in effect.
$profileDir = [Environment]::GetFolderPath([Environment+SpecialFolder]::UserProfile)
$cargoDir = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $profileDir '.cargo' }
$rustupDir = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $profileDir '.rustup' }
$labels = [ordered]@{ home = $profileDir; cargo = $cargoDir; rustup = $rustupDir; source = $source }
# A restricted build user may share an existing toolchain. rustup and
# cargo also consult USERPROFILE, which may differ from the shell folder.
if ($env:USERPROFILE -and $env:USERPROFILE -ine $profileDir) {
  $labels.profile = $env:USERPROFILE
  $labels.profileCargo = Join-Path $env:USERPROFILE '.cargo'
  $labels.profileRustup = Join-Path $env:USERPROFILE '.rustup'
}
$hostPaths = foreach ($pair in $labels.GetEnumerator()) {
  $path = [IO.Path]::GetFullPath($pair.Value, $source).TrimEnd('\')
  if (!$path -or $path.Length -lt 3) { throw 'Use a dedicated directory for the build inputs.' }
  [pscustomobject]@{ Path = $path; Label = $pair.Key }
}

# Also check the final files. A prebuilt binary, linker or external tool
# can introduce paths outside rustc's remapping.
function Assert-PortableArtifact([string]$File) {
  $bytes = [IO.File]::ReadAllBytes($File)
  $raw = [Text.Encoding]::Latin1.GetString($bytes)
  $needles = @($hostPaths.Path) + @('\.cargo\registry\src\', '\.rustup\toolchains\')
  foreach ($path in $needles) {
    foreach ($variant in @($path, $path.Replace('\','/'), $path.Replace('\','\\'))) {
      foreach ($encoding in @([Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
        $pattern = [Text.Encoding]::Latin1.GetString($encoding.GetBytes($variant))
        if ($raw.Contains($pattern, [StringComparison]::OrdinalIgnoreCase)) {
          throw "Build path in $([IO.Path]::GetFileName($File)). Rebuild without -SkipRustBuild or custom Rust flags."
        }
      }
    }
  }
}

if (-not $SkipRustBuild) {
  $flags = foreach ($dir in $hostPaths | Sort-Object { $_.Path.Length }) {
    foreach ($path in @($dir.Path, $dir.Path.Replace('\','/'))) {
      "--remap-path-prefix=$path=/build/$($dir.Label)"
    }
  }
  $config = 'target.x86_64-pc-windows-msvc.rustflags=' + (ConvertTo-Json -InputObject $flags -Compress)
  $cargo = [Diagnostics.ProcessStartInfo]::new()
  $cargo.FileName = (Get-Command cargo.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
  $cargo.WorkingDirectory = $source
  $cargo.UseShellExecute = $false
  foreach ($arg in @('build','--workspace','--release','--locked','--config',$config)) {
    $cargo.ArgumentList.Add($arg)
  }
  $proc = [Diagnostics.Process]::Start($cargo)
  try {
    $proc.WaitForExit()
    if ($proc.ExitCode) { throw 'Core build failed.' }
  } finally { $proc.Dispose() }
}
[void][IO.Directory]::CreateDirectory($build)

# Detect stale builds and RUSTFLAGS overrides before shipping a package
# that would require a separate Visual C++ redistributable.
function Assert-StandaloneBinary([string]$File) {
  $stream = [IO.File]::OpenRead($File)
  $pe = [Reflection.PortableExecutable.PEReader]::new($stream)
  try {
    if ($pe.PEHeaders.CoffHeader.Machine -ne 'Amd64') { throw "Expected a Windows x64 executable in $File" }
    $imports = $pe.PEHeaders.PEHeader.ImportTableDirectory
    $entries = $pe.GetSectionData($imports.RelativeVirtualAddress).GetReader(0,$imports.Size)
    while ($entries.RemainingBytes -ge 20) {
      $entries.Offset += 12
      $nameRva = $entries.ReadInt32()
      $entries.Offset += 4
      if (-not $nameRva) { break }
      $name = $pe.GetSectionData($nameRva).GetReader()
      $length = $name.IndexOf(0)
      if ($length -le 0) { throw "Invalid import name in $File" }
      $library = $name.ReadUTF8($length)
      if ($library -match '^(vcruntime|msvcp|concrt)[0-9].*\.dll$') {
        throw "Found a dynamic dependency on $library in ${File}. Rebuild with the repository x64 CRT settings."
      }
    }
  } finally {
    $pe.Dispose()
    $stream.Dispose()
  }
}

foreach ($name in @('forgemcp.exe','forgemcp-native-sandbox.exe','forgemcp-remote.exe')) {
  Assert-StandaloneBinary (Join-Path $release $name)
  Assert-PortableArtifact (Join-Path $release $name)
}
Write-Host 'PASS Core, MXC helper and remote adapter target x64 and do not import the VC++ redistributable.'

# Render each shell size directly from the mark's 40-unit geometry. The
# panel and installer use these native frames for their window icons too.
function New-DesktopIcon([string]$Destination) {
  Add-Type -AssemblyName System.Drawing
  $dark = [Drawing.SolidBrush]::new([Drawing.ColorTranslator]::FromHtml('#20242C'))
  $orange = [Drawing.SolidBrush]::new([Drawing.ColorTranslator]::FromHtml('#FF7846'))
  $shape = [Drawing.Drawing2D.GraphicsPath]::new()
  try {
    $shape.AddArc(0,0,16,16,180,90)
    $shape.AddArc(24,0,16,16,270,90)
    $shape.AddArc(24,24,16,16,0,90)
    $shape.AddArc(0,24,16,16,90,90)
    $shape.CloseFigure()
    $glyph = [Drawing.Point[]]@([Drawing.Point]::new(10,9),[Drawing.Point]::new(30,9),
      [Drawing.Point]::new(27,14),[Drawing.Point]::new(16,14),[Drawing.Point]::new(16,18),
      [Drawing.Point]::new(24,18),[Drawing.Point]::new(21,23),[Drawing.Point]::new(16,23),
      [Drawing.Point]::new(16,30),[Drawing.Point]::new(10,30))
    $dash = [Drawing.Point[]]@([Drawing.Point]::new(23,25),[Drawing.Point]::new(32,25),
      [Drawing.Point]::new(29,30),[Drawing.Point]::new(20,30))
    $frames = foreach ($size in 16,20,24,28,30,32,36,40,42,48,56,60,64,72,80,96,128,160,256) {
      $bitmap = [Drawing.Bitmap]::new($size,$size)
      $graphics = [Drawing.Graphics]::FromImage($bitmap)
      $stream = [IO.MemoryStream]::new()
      try {
        $graphics.SmoothingMode = [Drawing.Drawing2D.SmoothingMode]::AntiAlias
        $graphics.PixelOffsetMode = [Drawing.Drawing2D.PixelOffsetMode]::Half
        $graphics.ScaleTransform($size / 40.0,$size / 40.0)
        $graphics.FillPath($dark,$shape)
        $graphics.FillPolygon([Drawing.Brushes]::White,$glyph)
        $graphics.FillPolygon($orange,$dash)
        $bitmap.Save($stream,[Drawing.Imaging.ImageFormat]::Png)
        [pscustomobject]@{ Size = $size; Data = $stream.ToArray() }
      } finally {
        $stream.Dispose()
        $graphics.Dispose()
        $bitmap.Dispose()
      }
    }
  } finally {
    $shape.Dispose()
    $dark.Dispose()
    $orange.Dispose()
  }

  $writer = [IO.BinaryWriter]::new([IO.File]::Create($Destination))
  try {
    # ICO has a 6-byte header followed by one 16-byte entry per PNG.
    $writer.Write([byte[]]@(0,0,1,0))
    $writer.Write([uint16]$frames.Count)
    $offset = 6 + 16 * $frames.Count
    foreach ($frame in $frames) {
      $dimension = $frame.Size % 256  # 0 encodes a 256-pixel dimension.
      $writer.Write([byte[]]@($dimension,$dimension,0,0,1,0,32,0))
      $writer.Write([uint32]$frame.Data.Length)
      $writer.Write([uint32]$offset)
      $offset += $frame.Data.Length
    }
    foreach ($frame in $frames) { $writer.Write($frame.Data) }
  } finally { $writer.Dispose() }
}

$icon = Join-Path $build 'ForgeMCP.ico'
New-DesktopIcon $icon
$files = [ordered]@{
  'Panel.xaml' = Join-Path $ui 'Panel.xaml'
  'Dialog.xaml' = Join-Path $ui 'Dialog.xaml'
  'forgemcp.exe' = Join-Path $release 'forgemcp.exe'
  'forgemcp-remote.exe' = Join-Path $release 'forgemcp-remote.exe'
  'forgemcp-native-sandbox.exe' = Join-Path $release 'forgemcp-native-sandbox.exe'
  'invoke-active-forgemcp.ps1' = Join-Path $PSScriptRoot 'desktop-core.ps1'
  'start-forgemcp-tunnel.ps1' = Join-Path $adapter 'start-forgemcp-tunnel.ps1'
  'invoke-core.ps1' = Join-Path $adapter 'invoke-core.ps1'
  'client-updates.ps1' = Join-Path $adapter 'client-updates.ps1'
  'client-compatibility.json' = Join-Path $adapter 'client-compatibility.json'
  'LICENSE' = Join-Path $source 'LICENSE'
}
$settings = @('/nologo','/platform:x64','/optimize+','/warn:4','/warnaserror+','/codepage:65001',
  "/win32icon:$icon","/win32manifest:$ui\app.manifest")
foreach ($library in @('System','System.Core','System.Net.Http','System.IO.Compression','System.Web.Extensions','Microsoft.CSharp','System.Xaml',
    'System.Drawing','System.Windows.Forms','System.Security',
    'WPF\PresentationCore','WPF\PresentationFramework','WPF\WindowsBase')) {
  $settings += "/reference:$fx\$library.dll"
}
foreach ($pair in $files.GetEnumerator()) {
  if (-not (Test-Path -LiteralPath $pair.Value -PathType Leaf)) { throw "Missing desktop input $($pair.Value)" }
  $settings += "/resource:$($pair.Value),$($pair.Key)"
}
$code = @('Installation.cs','PanelPreferences.cs','Commands.cs','TunnelDownload.cs','TunnelPowerShell.cs','FolderPicker.cs',
  'Dialogs.cs','ToolPresentation.cs','ToolPins.cs','BuildEnvironments.cs','ProjectBindings.cs','ToolManagement.cs','ConnectionAccess.cs','ShellNetwork.cs','GeminiLink.cs','GeminiLog.cs','Remote.cs','Tray.cs','PanelInstance.cs','App.cs') | ForEach-Object { Join-Path $ui $_ }
$setup = Join-Path $build 'ForgeMCP-Setup.exe'
& $compiler @settings /target:winexe "/out:$setup" @code
if ($LASTEXITCODE) { throw 'Desktop build failed.' }
Assert-PortableArtifact $setup
Write-Host 'PASS build-path checks on the three release binaries and installer.'
# Verify every byte of the user-facing package independently of the test build.
$assembly = [Reflection.Assembly]::Load([IO.File]::ReadAllBytes($setup))
$resources = $assembly.GetManifestResourceNames()
if (@(Compare-Object @($files.Keys) $resources).Count) { throw 'Unexpected setup resources.' }
foreach ($pair in $files.GetEnumerator()) {
  $stream = $assembly.GetManifestResourceStream($pair.Key)
  try {
    if ((Get-FileHash -InputStream $stream).Hash -cne (Get-FileHash -LiteralPath $pair.Value).Hash) {
      throw "Embedded payload mismatch for $($pair.Key)"
    }
  } finally { $stream.Dispose() }
}
Write-Host "PASS $($resources.Count) original setup resources, including Core, MXC helper and unmodified adapter."

if ($TestPanel) {
  $test = Join-Path $build 'ForgeMCP-PanelTest.exe'
  # Redirect only the test executable's embedded scripts. Its resolved private
  # directory is two parents above the test runtime. The setup embeds the
  # original launcher and has no environment switch for changing state roots.
  $launcherFile = 'start-forgemcp-tunnel.ps1'
  $testLauncher = Join-Path $build 'test-launcher.ps1'
  $original = [IO.File]::ReadAllText($files[$launcherFile])
  $folderCall = '[Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)'
  if (($original.Split($folderCall,[StringSplitOptions]::None)).Count -ne 5) {
    throw 'Review the test launcher storage boundary before running a panel fixture.'
  }
  $fixtureRoot = '[IO.Path]::GetFullPath((Join-Path $PSScriptRoot ''..\..''))'
  $fixture = $original.Replace($folderCall,$fixtureRoot)
  # Feed the profile produced by the normal setup path to the official
  # in-memory control plane. Never run a hosted connection in the fixture.
  $begin = $fixture.IndexOf('    $clientArguments = ',[StringComparison]::Ordinal)
  $end = $fixture.LastIndexOf('  } finally {',[StringComparison]::Ordinal)
  if ($begin -lt 0 -or $end -le $begin -or -not $fixture.Substring($begin,$end-$begin).Contains('tunnel-client run')) {
    throw 'Review the adapter commands before starting the panel proxy.'
  }
  $devProxy = @'
    $env:LOCALAPPDATA = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
    $urls = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\urls.json'))
    $local = @('dev','proxy','--profile-dir',[string]$connection.profileDirectory,'--profile',$profile,
      '--listen','127.0.0.1:0','--duration','120s','--readiness-timeout','20s','--url-file',$urls)
    Invoke-TunnelClient -Executable ([string]$connection.tunnelClient) -Arguments $local -Operation 'dev proxy'
'@
  $fixture = $fixture.Substring(0,$begin) + $devProxy + [Environment]::NewLine + $fixture.Substring($end)
  $bridgeFile = 'invoke-core.ps1'
  $testBridge = Join-Path $build 'test-bridge.ps1'
  $bridge = [IO.File]::ReadAllText($files[$bridgeFile])
  if (($bridge.Split($folderCall,[StringSplitOptions]::None)).Count -ne 2) {
    throw 'Review desktop bridge storage before using the profile test.'
  }
  [IO.File]::WriteAllText($testBridge,$bridge.Replace($folderCall,$fixtureRoot),[Text.UTF8Encoding]::new($false))
  [IO.File]::WriteAllText($testLauncher,$fixture,[Text.UTF8Encoding]::new($false))
  $testSettings = foreach ($option in $settings) {
    $testOption = $option.Replace("/resource:$($files[$launcherFile]),$launcherFile","/resource:$testLauncher,$launcherFile")
    $testOption.Replace("/resource:$($files[$bridgeFile]),$bridgeFile","/resource:$testBridge,$bridgeFile")
  }
  & $compiler @testSettings /define:PANEL_TEST /target:exe "/out:$test" @code (Join-Path $ui 'Smoke.cs') (Join-Path $ui 'TraySmoke.cs')
  if ($LASTEXITCODE) { throw 'Desktop test compilation failed.' }
  $testArguments = @()
  if ($TestPanelBindings) { $testArguments += '--binding-management' }
  if ($TestTunnelSettings) { $testArguments += '--tunnel-settings=' + (Resolve-Path -LiteralPath $TestClientArchive).Path }
  elseif ($TestClientArchive) { $testArguments += (Resolve-Path -LiteralPath $TestClientArchive).Path }
  elseif ($TestClientDownload) { $testArguments += '--download' }
  if ($TestPowerShellArchive) { $testArguments += (Resolve-Path -LiteralPath $TestPowerShellArchive).Path }
  elseif ($TestPowerShellDownload) { $testArguments += '--download' }
  & $test @testArguments
  if ($LASTEXITCODE) { throw 'Desktop smoke test failed.' }
}

if ($TestOnly) {
  # A rebuild changes the installer even when all embedded inputs are the
  # same. Always replace the test checksum after successful validation.
  $digest = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash.ToLowerInvariant()
  $temporary = "$setup.$([Guid]::NewGuid().ToString('N')).tmp"
  [IO.File]::WriteAllText($temporary,"$digest  ForgeMCP-Setup.exe`n",[Text.Encoding]::ASCII)
  [IO.File]::Move($temporary,"$setup.sha256",$true)
  Write-Host 'Test build and checksum kept in target/desktop. Existing dist package left untouched.'
  return
}

# Preserve the last tested installer if compilation or acceptance fails.
[void][IO.Directory]::CreateDirectory($output)
$package = Join-Path $output 'ForgeMCP-Setup.exe'
$checksum = "$package.sha256"
$staged = "$package.$([Guid]::NewGuid().ToString('N')).tmp"
[IO.File]::Copy($setup,$staged,$false)
$digest = (Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash
if ($digest -cne (Get-FileHash -LiteralPath $setup).Hash) { throw 'Staged package checksum mismatch.' }
[IO.File]::WriteAllText("$staged.sha256","$($digest.ToLowerInvariant())  ForgeMCP-Setup.exe`n",[Text.Encoding]::ASCII)
[IO.File]::Move($staged,$package,$true)
[IO.File]::Move("$staged.sha256",$checksum,$true)
Get-FileHash -LiteralPath $package -Algorithm SHA256 | Format-List

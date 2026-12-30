# Internal launcher helper, not a user profile. Bindings are JSON data from
# the local project record, never interpolated into a PowerShell program.
$forgeBindings = $null
if ($env:FORGEMCP_TOOL_BINDINGS) {
    $forgeBindings = ConvertFrom-Json -InputObject $env:FORGEMCP_TOOL_BINDINGS
}
if ($null -ne $env:FORGEMCP_TOOL_BINDINGS) { Remove-Item -LiteralPath Env:FORGEMCP_TOOL_BINDINGS }

# This helper is loaded separately from the per-profile initialization steps.
# Before the resolver exists, javac or jar itself may hit JDK-8352728.
function Invoke-ForgeResolverTool([string]$stage,[string]$exe,[string[]]$arguments) {
    # Windows PowerShell treats redirected native stderr as error records,
    # including ordinary JVM notices. Stream the original diagnostics through.
    $ErrorActionPreference = 'Continue'
    $PSNativeCommandUseErrorActionPreference = $false
    $security = $denied = $realPath = $false
    & $exe @arguments 2>&1 | ForEach-Object {
        if ($_ -is [System.Management.Automation.ErrorRecord]) {
            $line = $_.ToString()
            [Console]::Error.WriteLine($line)
            if ($line.Contains('Error loading java.security file')) { $security = $true }
            if ($line.Contains('AccessDeniedException') -and $line.Contains('java.security')) { $denied = $true }
            if ($line.Contains('WindowsPath.toRealPath')) { $realPath = $true }
        } else { $_ }
    }
    # In 5.1 even a successful JVM notice can make $? false.
    if ($LASTEXITCODE -ne 0) {
        $message = "Could not $stage the Java path resolver."
        if ($security -and $denied -and $realPath) {
            $message += ' Possible JDK-8352728. Select JBRSDK 25.0.5.1 (b635.117) or a JDK containing the fix in the project Android Gradle settings. Do not expand directory permissions.'
        }
        throw $message
    }
}

function Get-ForgeBinding([string]$id) {
    if (!$forgeBindings) { return $null }
    $property = $forgeBindings.bindings.PSObject.Properties[$id]
    if (!$property) { return $null } # Existing unbound environment.
    $selection = $property.Value
    $definition = $forgeBindings.definitions.PSObject.Properties[$id]
    if (!$definition) { throw 'Unknown project build environment.' }
    $defs = $definition.Value
    $roots = ConvertFrom-Json -InputObject $env:FORGEMCP_TOOL_ROOTS
    $cmp = [StringComparison]::OrdinalIgnoreCase
    foreach ($dep in $defs.PSObject.Properties) {
        $key = $dep.Name
        $def = $dep.Value
        # Catch detailed filesystem errors to avoid including private paths.
        try {
            $entry = $selection.PSObject.Properties[$key]
            if (!$entry -or !$entry.Value) { throw 'Missing entry' }
            $binding = $entry.Value
            if ($null -eq $binding.path) {
                if (!$def.optional) { throw 'Missing required path' }
                continue
            }
            $path = [IO.Path]::GetFullPath([string]$binding.path).TrimEnd('\')
            foreach ($grant in $def.grants) {
                $target = if ($grant) { [IO.Path]::Combine($path,$grant) } else { $path }
                $authorized = $false
                foreach ($root in $roots) {
                    $base = [IO.Path]::GetFullPath([string]$root).TrimEnd('\')
                    if ($target.Equals($base,$cmp) -or $target.StartsWith($base+'\',$cmp)) {
                        $authorized = $true
                        break
                    }
                }
                if (!$authorized -or ![IO.Directory]::Exists($target)) { throw 'Missing grant' }
            }
            if ($key -in @('python','wheels')) {
                if ($path.Split('\') -contains 'WindowsApps' -or
                    ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint)) { throw 'Invalid root' }
            }
            # Paths above a minimally authorized cache may not be listable.
            # Check only the required markers, not the parent cache directory.
            foreach ($marker in $def.markers) {
                $target = [IO.Path]::Combine($path,$marker)
                if ($key -eq 'python') {
                    $part = $path
                    foreach ($component in $marker.Split('\')) {
                        $part = [IO.Path]::Combine($part,$component)
                        if ([IO.File]::GetAttributes($part) -band [IO.FileAttributes]::ReparsePoint) { throw 'Linked marker' }
                    }
                }
                if ($marker.EndsWith('\')) {
                    if (![IO.Directory]::Exists($target)) { throw 'Missing directory' }
                } elseif (![IO.File]::Exists($target)) { throw 'Missing file' }
            }
            if ($key -eq 'python') {
                if ([IO.File]::Exists("$path\pyvenv.cfg") -or [IO.Directory]::Exists("$path\pyvenv.cfg")) { throw 'Virtual environment' }
                $reader = [IO.BinaryReader]::new([IO.File]::OpenRead("$path\python.exe"))
                try {
                    if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'Invalid executable' }
                    $reader.BaseStream.Position = 60
                    $offset = $reader.ReadInt32()
                    if ($offset -lt 64 -or $offset -gt 1048576) { throw 'Invalid executable' }
                    $reader.BaseStream.Position = $offset
                    if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) { throw 'Expected x64' }
                } finally { $reader.Dispose() }
            }
        } catch {
            throw "Build environment $id ($key): selected directory unavailable or not authorized. Restore permission or confirm another selection."
        }
        # Unknown is a meaningful confirmed metadata state too. If a
        # version becomes readable (or a known version disappears), require
        # local confirmation just as for a known-to-known change.
        $actual = $null
        try { $actual = Get-ForgeToolVersion $key $path } catch {}
        if (![string]::Equals([string]$actual,[string]$binding.version,[StringComparison]::Ordinal)) {
            throw "Build environment $id ($key): selected tool version changed or cannot be verified. Reconfirm the version in project configuration."
        }
    }
    return $selection
}

function Get-ForgeToolVersion([string]$key,[string]$path) {
    $relative = switch ($key) {
        'jdk' { 'release' }
        'goroot' { 'VERSION' }
        'node' { 'node.exe' }
        'python' { 'python.exe' }
        'rust' { 'bin\rustc.exe' }
        default { return $null }
    }
    $file = [IO.Path]::Combine($path,$relative)
    if (([IO.File]::GetAttributes($file) -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
    $parent = [IO.Path]::GetDirectoryName($file)
    if (([IO.File]::GetAttributes($parent) -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $null }
    if ($key -in @('node','rust','python')) {
        $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($file)
        $candidates = @($info.ProductVersion,$info.FileVersion)
    } else {
        $stream = [IO.File]::OpenRead($file)
        try {
            if ($stream.Length -gt 65536) { return $null }
            $bytes = New-Object byte[] ([int]$stream.Length)
            $count = 0
            while ($count -lt $bytes.Length) {
                $read = $stream.Read($bytes,$count,$bytes.Length-$count)
                if (!$read) { break }
                $count += $read
            }
            $contents = [Text.Encoding]::UTF8.GetString($bytes,0,$count).TrimStart([char]0xFEFF)
        } finally { $stream.Dispose() }
        if ($key -eq 'goroot') { $candidates = @($contents.Split([char]10)[0]) }
        else {
            $m = [regex]::Match($contents,'(?m)^JAVA_VERSION="([^"\r\n]+)"\r?$')
            $candidates = if ($m.Success) { @($m.Groups[1].Value) } else { @() }
        }
    }
    foreach ($value in $candidates) {
        if ([string]::IsNullOrWhiteSpace($value)) { continue }
        $value = $value.Trim()
        if ($value.Length -gt 128) { continue }
        if ($key -eq 'goroot') {
            if ($value -cmatch '\Ago[0-9]+\.[0-9]+(?:\.[0-9]+)?(?:(?:beta|rc)[0-9]+)?\z') { return $value }
        } else {
            $m = [regex]::Match($value,'\A(v?[0-9]+(?:[._][0-9]+)*(?:[-+][0-9A-Za-z.+-]+)?)(?: \([0-9a-f]+ [0-9-]+\))?\z')
            if ($m.Success) { return $m.Groups[1].Value }
        }
    }
    return $null
}

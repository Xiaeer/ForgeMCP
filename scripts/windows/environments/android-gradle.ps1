$props = Join-Path $PWD.Path 'gradle\wrapper\gradle-wrapper.properties'
if (![IO.File]::Exists($props) -or ![IO.File]::Exists("$PWD\gradlew.bat")) { return }
# Legacy only: Windows PowerShell 5.1 returns this array as one object.
$roots = $env:FORGEMCP_TOOL_ROOTS | ConvertFrom-Json
function Find-ToolRoot([string]$Label, [string[]]$Markers) {
    $candidates = @(foreach ($root in $roots) {
        $valid = $true
        foreach ($marker in $Markers) {
            if (!(Test-Path -LiteralPath (Join-Path $root $marker))) { $valid = $false; break }
        }
        if ($valid) { $root }
    })
    if ($candidates.Count -ne 1) { throw "Expected exactly one authorized $Label directory." }
    return $candidates[0]
}
function Test-JdkRoot([string]$Root) {
    return [IO.File]::Exists("$Root\bin\java.exe") -and [IO.File]::Exists("$Root\bin\javac.exe") -and [IO.File]::Exists("$Root\release")
}
$binding = Get-ForgeBinding 'android-gradle'
if ($null -ne $binding) {
    $env:JAVA_HOME = $binding.jdk.path
    $env:ANDROID_HOME = $binding.sdk.path
    $dists = Join-Path $binding.gradle.path 'wrapper\dists'
    $env:GRADLE_RO_DEP_CACHE = Join-Path $binding.gradle.path 'caches'
} else {
    $gradleHomes = @($roots | Where-Object { [IO.Directory]::Exists("$_\wrapper\dists") -and [IO.Directory]::Exists("$_\caches") })
    if ($gradleHomes.Count -eq 1) {
        $dists = Join-Path $gradleHomes[0] 'wrapper\dists'
        $env:GRADLE_RO_DEP_CACHE = Join-Path $gradleHomes[0] 'caches'
    } else {
        $stores = @($roots | Where-Object { [IO.Path]::GetFileName($_) -eq 'dists' })
        if ($stores.Count -ne 1) { throw 'Expected an authorized Gradle cache or wrapper dists directory.' }
        $dists = $stores[0]
        $env:GRADLE_RO_DEP_CACHE = Find-ToolRoot 'Gradle cache' @('modules-2')
    }
    $env:ANDROID_HOME = Find-ToolRoot 'Android SDK' @('build-tools','platforms')
    $jdks = @($roots | Where-Object { Test-JdkRoot $_ })
    if (!$jdks.Count) {
        $programs = @($env:ProgramFiles, [Environment]::GetEnvironmentVariable('ProgramFiles(x86)'), $env:ProgramW6432) | Where-Object { $_ }
        $candidates = foreach ($base in $programs) {
            "$base\Android\Android Studio\jbr"
            foreach ($entry in $env:PATH.Split(';')) {
                if ($entry.StartsWith("$base\", [StringComparison]::OrdinalIgnoreCase) -and $entry -match '\\jbr\\bin\\?$') {
                    [IO.Path]::GetDirectoryName($entry.TrimEnd('\'))
                }
            }
        }
        $jdks = @($candidates | Sort-Object -Unique | Where-Object { Test-JdkRoot $_ })
    }
    if (!$jdks.Count) { throw 'No accessible JDK. Select a JDK or Android Studio jbr root in Build Environments.' }
    if ($jdks.Count -gt 1) { throw 'Multiple JDKs found. Keep one JDK root authorized for this project.' }
    $env:JAVA_HOME = $jdks[0]
}
$env:ANDROID_USER_HOME = Join-Path $env:FORGEMCP_TOOL_HOME 'android'
[void][IO.Directory]::CreateDirectory($env:ANDROID_USER_HOME)
$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"
$env:ANDROID_SDK_ROOT = $env:ANDROID_HOME
if ($binding -and ([IO.File]::Exists("$PWD\gradle\gradle-daemon-jvm.properties") -or
    ([IO.File]::Exists("$PWD\gradle.properties") -and (Select-String -LiteralPath "$PWD\gradle.properties" -Pattern '^\s*org\.gradle\.java\.home\s*[:=]' -Quiet)))) {
    Write-Warning 'Gradle daemon JVM is project-configured; JAVA_HOME selects the launcher only. Verify daemon JVM and compilation toolchain separately.'
}
# Keep Java user.home in private scratch; never import host Gradle settings.
$env:JAVA_TOOL_OPTIONS = "`"-Duser.home=$env:HOME`""
if (Select-String -LiteralPath "$env:JAVA_HOME\release" -Pattern '^IMPLEMENTOR="JetBrains' -Quiet) {
    $env:JAVA_TOOL_OPTIONS += ' -Djbr.java.io.use.nio=false'
}
$env:GRADLE_USER_HOME = Join-Path $env:HOME 'g'
$utf8 = [Text.UTF8Encoding]::new($false)

$tools = Get-ChildItem -LiteralPath "$env:ANDROID_HOME\build-tools" -Directory |
    Where-Object { $_.Name -match '^\d+\.\d+\.\d+$' -and [IO.File]::Exists("$($_.FullName)\aapt2.exe") } |
    Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
if (!$tools) { throw 'No installed Android SDK build-tools with aapt2.exe.' }

$line = Get-Content -LiteralPath $props | Where-Object { $_ -match '^\s*distributionUrl\s*=' } | Select-Object -Last 1
$url = ($line -split '=', 2)[1].Trim().Replace('\:', ':')
if ($url -cnotmatch '^https://[^\s?#@]+/(gradle-[0-9][0-9a-zA-Z.-]*-(?:bin|all))\.zip$') {
    throw 'Expected an HTTPS Gradle bin or all distribution URL for the offline wrapper.'
}
$name = $Matches[1]
# Standard Gradle PathAssembler cache key.
$md5 = [Security.Cryptography.MD5]::Create()
try { $bytes = $md5.ComputeHash($utf8.GetBytes($url)) } finally { $md5.Dispose() }
[Array]::Reverse($bytes)
$value = [Numerics.BigInteger]::new([byte[]]($bytes + 0))
$key = ''
do {
    $key = '0123456789abcdefghijklmnopqrstuvwxyz'[[int]($value % 36)] + $key
    $value = [Numerics.BigInteger]::Divide($value, 36)
} while ($value -gt 0)

$relative = "wrapper\dists\$name\$key"
$from = Join-Path $dists "$name\$key"
$to = Join-Path $env:GRADLE_USER_HOME $relative
$expanded = $name -replace '-(bin|all)$', ''
if (![IO.File]::Exists("$from\$name.zip.ok") -or ![IO.File]::Exists("$from\$expanded\bin\gradle.bat")) {
    throw "Offline Gradle distribution $name is missing in the authorized wrapper cache."
}
[void][IO.Directory]::CreateDirectory($to)
Copy-Item -LiteralPath "$from\$expanded" -Destination $to -Recurse
Copy-Item -LiteralPath "$from\$name.zip.ok" -Destination $to

$aapt = "$($tools.FullName)\aapt2.exe".Replace('\','/')
[IO.File]::WriteAllLines("$env:GRADLE_USER_HOME\gradle.properties", @(
    'org.gradle.daemon=false'
    'kotlin.compiler.execution.strategy=in-process'
    "android.aapt2FromMavenOverride=$aapt"
), $utf8)

# The NIO resolver works around restricted ancestor enumeration.
$version = Select-String -LiteralPath "$env:JAVA_HOME\release" -Pattern '^JAVA_VERSION="(\d+)' | Select-Object -First 1
if ($version -and [int]$version.Matches[0].Groups[1].Value -ge 24) {
    $agentDir = Join-Path $env:HOME 'nio'
    $classes = Join-Path $agentDir 'classes'
    [void][IO.Directory]::CreateDirectory($classes)
    [IO.File]::WriteAllText("$agentDir\MxcRealPath.java", $agentSource, $utf8)
    [IO.File]::WriteAllText("$agentDir\manifest", "Premain-Class: MxcRealPath`nCan-Retransform-Classes: true`n", $utf8)
    & "$env:JAVA_HOME\bin\javac.exe" -proc:none -source 17 -target 17 '-Xlint:-options' -classpath $classes -d $classes "$agentDir\MxcRealPath.java"
    if ($LASTEXITCODE) { throw 'Could not compile the Java path resolver.' }
    & "$env:JAVA_HOME\bin\jar.exe" --create --file "$agentDir\realpath.jar" --manifest "$agentDir\manifest" -C $classes .
    if ($LASTEXITCODE) { throw 'Could not package the Java path resolver.' }
    $env:JAVA_TOOL_OPTIONS += " `"-javaagent:$agentDir\realpath.jar`""
}

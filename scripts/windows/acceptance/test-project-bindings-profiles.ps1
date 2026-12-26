# Run in a fresh PowerShell process (5.1 or 7). Synthetic profile/launcher
# checks only; this does not replace the new Core's real MXC acceptance.
$ErrorActionPreference = 'Stop'
$profiles = Join-Path (Split-Path $PSScriptRoot) 'environments'
$base = Join-Path ([IO.Path]::GetTempPath()) ('forge-p3-' + [Guid]::NewGuid().ToString('N'))
$oldLocation = Get-Location
function P($path) { Join-Path $base $path }
function D($path) { [void][IO.Directory]::CreateDirectory((P $path)) }
function F($path,$text='') {
    $file = P $path
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($file))
    [IO.File]::WriteAllText($file,$text)
}
function Assert($ok,$label) {
    if (!$ok) { throw "FAILED $label" }
    Write-Output "PASS $label"
}
function ExpectFailure([scriptblock]$action,[string]$message,[string]$label) {
    $failed = $false
    try { & $action } catch { $failed = $_.Exception.Message -match $message }
    Assert $failed $label
}
function SetRoots([string[]]$items) {
    $env:FORGEMCP_TOOL_ROOTS = ConvertTo-Json -Compress -InputObject @($items | ForEach-Object { P $_ })
}
function SetBindings($items) {
    # Synthetic registry metadata mirrors the shipped environment catalog.
    $definitions = @{
        'android-gradle' = @{
            jdk=@{markers=@('bin\java.exe','bin\javac.exe','bin\jar.exe','release');grants=@('');optional=$false}
            sdk=@{markers=@('build-tools\','platforms\');grants=@('');optional=$false}
            gradle=@{markers=@('caches\modules-2\','wrapper\dists\');grants=@('caches','wrapper\dists');optional=$false}
        }
        'node-npm' = @{
            node=@{markers=@('node.exe','npm.cmd');grants=@('');optional=$false}
            npm=@{markers=@('_cacache\');grants=@('');optional=$false}
        }
        'go' = @{
            goroot=@{markers=@('bin\go.exe','VERSION','src\runtime\','pkg\tool\');grants=@('');optional=$false}
            gomodcache=@{markers=@('cache\download\');grants=@('cache\download');optional=$true}
        }
        'rust-cargo' = @{
            rust=@{markers=@('bin\rustc.exe','bin\cargo.exe','lib\rustlib\x86_64-pc-windows-msvc\lib\');grants=@('');optional=$false}
            cargo=@{markers=@('registry\index\','registry\cache\');grants=@('registry\index','registry\cache');optional=$true}
        }
    }
    $env:FORGEMCP_TOOL_BINDINGS = ConvertTo-Json -Compress -Depth 8 -InputObject @{bindings=$items;definitions=$definitions}
}
try {
    D home; D private; D docs
    $env:HOME = P home
    $env:FORGEMCP_TOOL_HOME = P private
    foreach ($name in 'a','b') {
        F "node-$name\node.exe"; F "node-$name\npm.cmd"; D "npm-$name\_cacache"
        F "go-$name\bin\go.exe"; F "go-$name\VERSION" 'go1.26.0'
        D "go-$name\src\runtime"; D "go-$name\pkg\tool"; D "modules-$name\cache\download"
        F "rust-$name\bin\cargo.exe"; F "rust-$name\bin\rustc.exe"
        D "rust-$name\lib\rustlib\x86_64-pc-windows-msvc\lib"
        F "cargo-$name\registry\index\index-$name" $name
        F "cargo-$name\registry\cache\cache-$name" $name
        F "jdk-$name\bin\java.exe"; F "jdk-$name\bin\javac.exe"; F "jdk-$name\bin\jar.exe"
        F "jdk-$name\release" ('JAVA_VERSION="' + $(if($name -eq 'a') {'17.0.12'}else{'21.0.6'}) + '"')
        F "sdk-$name\build-tools\35.0.0\aapt2.exe"; D "sdk-$name\platforms"
        D "gradle-$name\caches\modules-2"
    }
    # The synthetic wrapper distribution only needs the expected cache key,
    # completion marker and launcher file; no external program is executed.
    $url = 'https://example.test/gradle-8.12-bin.zip'
    $md5 = [Security.Cryptography.MD5]::Create()
    try { $bytes = $md5.ComputeHash([Text.Encoding]::UTF8.GetBytes($url)) } finally { $md5.Dispose() }
    [Array]::Reverse($bytes)
    $value = [Numerics.BigInteger]::new([byte[]]($bytes + 0))
    $key = ''
    do {
        $key = '0123456789abcdefghijklmnopqrstuvwxyz'[[int]($value % 36)] + $key
        $value = [Numerics.BigInteger]::Divide($value,36)
    } while ($value -gt 0)
    foreach ($name in 'a','b') {
        $relative = "gradle-$name\wrapper\dists\gradle-8.12-bin\$key"
        F "$relative\gradle-8.12-bin.zip.ok"
        F "$relative\gradle-8.12\bin\gradle.bat" $name
    }
    F 'web\package.json' '{}'
    F 'server\go.mod' 'module example.test/fixture'
    F 'rust\Cargo.toml' '[package]'
    F 'android\gradlew.bat'
    F 'android\gradle\wrapper\gradle-wrapper.properties' "distributionUrl=$url"
    F 'android\gradle\gradle-daemon-jvm.properties' 'toolchainVersion=21'
    $allRoots = @('node-a','node-b','npm-a','npm-b','go-a','go-b','modules-a\cache\download','modules-b\cache\download',
        'rust-a','rust-b','cargo-a\registry\index','cargo-a\registry\cache','cargo-b\registry\index','cargo-b\registry\cache',
        'jdk-a','jdk-b','sdk-a','sdk-b','gradle-a\caches','gradle-a\wrapper\dists','gradle-b\caches','gradle-b\wrapper\dists')
    $bindings = @{
        'node-npm' = @{node=@{path=(P node-b);version=$null};npm=@{path=(P npm-b);version=$null}}
        go = @{goroot=@{path=(P go-b);version='go1.26.0'};gomodcache=@{path=$null;version=$null}}
        'rust-cargo' = @{rust=@{path=(P rust-b);version=$null};cargo=@{path=(P cargo-b);version=$null}}
        'android-gradle' = @{jdk=@{path=(P jdk-a);version='17.0.12'};sdk=@{path=(P sdk-b);version=$null};gradle=@{path=(P gradle-b);version=$null}}
    }
    SetRoots $allRoots
    SetBindings $bindings
    . "$profiles\project-bindings.ps1"
    Set-Location (P web)
    & "$profiles\node-npm.ps1"
    Assert ($env:PATH.StartsWith((P node-b)+';')) 'Node binding exact despite multiple authorized roots'
    Assert ($env:npm_config_cache -eq (P npm-b)) 'npm cache exact'
    Set-Location (P server)
    & "$profiles\go.ps1"
    Assert ($env:GOROOT -eq (P go-b)) 'Go exact GOROOT'
    Assert ($env:GOPROXY -eq 'off') 'Go explicit omission ignores authorized legacy caches'
    $bindings.go.gomodcache.path = P modules-b
    SetBindings $bindings; . "$profiles\project-bindings.ps1"
    & "$profiles\go.ps1"
    Assert ($env:GOPROXY -eq ([Uri]::new((P modules-b\cache\download))).AbsoluteUri) 'Go exact selected file proxy'
    SetRoots @('go-a','modules-b\cache\download')
    ExpectFailure { & "$profiles\go.ps1" } 'not authorized' 'Go fails on selected grant revoked despite alternative'
    Set-Location (P docs)
    & "$profiles\go.ps1"
    Assert $true 'Nonmatching cwd skips validation'
    SetRoots $allRoots
    Set-Location (P server)
    & "$profiles\go.ps1"
    Assert ($env:GOROOT -eq (P go-b)) 'Restored grant uses original Go binding'
    F 'go-b\VERSION' 'go1.26.1'
    ExpectFailure { & "$profiles\go.ps1" } 'version changed' 'Known version change rejects run'
    F 'go-b\VERSION' 'go1.26.0'
    $bindings.go.goroot.version = $null
    SetBindings $bindings; . "$profiles\project-bindings.ps1"
    ExpectFailure { & "$profiles\go.ps1" } 'version changed' 'Unknown version becoming known requires confirmation'
    $bindings.go.goroot.version = 'go1.26.0'
    SetBindings $bindings; . "$profiles\project-bindings.ps1"

    Set-Location (P rust)
    & "$profiles\rust-cargo.ps1"
    Assert ($env:PATH.StartsWith((P 'rust-b\bin')+';')) 'Rust binding exact'
    Assert ($env:CARGO_HOME -eq (P 'private\cargo')) 'Cargo uses project-private home'
    Assert (([IO.File]::Exists((P 'private\cargo\registry\index\index-b'))) -and ![IO.File]::Exists((P 'private\cargo\registry\index\index-a'))) 'Only selected Cargo index copied'
    Assert (([IO.File]::Exists((P 'private\cargo\registry\cache\cache-b'))) -and ![IO.File]::Exists((P 'private\cargo\registry\cache\cache-a'))) 'Only selected Cargo package cache copied'

    Set-Location (P android)
    & "$profiles\android-gradle.ps1"
    Assert ($env:JAVA_HOME -eq (P jdk-a)) 'Android launcher JDK exact'
    Assert ($env:ANDROID_HOME -eq (P sdk-b)) 'Android SDK exact'
    Assert ($env:GRADLE_RO_DEP_CACHE -eq (P 'gradle-b\caches')) 'Gradle dependency cache exact'
    Assert ((Get-Content -LiteralPath "$env:GRADLE_USER_HOME\wrapper\dists\gradle-8.12-bin\$key\gradle-8.12\bin\gradle.bat" -Raw) -eq 'b') 'Gradle wrapper uses selected distribution'
    D home-b
    $env:HOME = P home-b
    $bindings.'android-gradle'.jdk = @{path=(P jdk-b);version='21.0.6'}
    SetBindings $bindings; . "$profiles\project-bindings.ps1"
    & "$profiles\android-gradle.ps1"
    Assert ($env:JAVA_HOME -eq (P jdk-b)) 'Only JDK selection changed'
    Assert (($env:ANDROID_HOME -eq (P sdk-b)) -and ($env:GRADLE_RO_DEP_CACHE -eq (P 'gradle-b\caches'))) 'Other Android choices retained'
    Set-Location (P web)
    & "$profiles\node-npm.ps1"
    Assert (($env:PATH.StartsWith((P node-b)+';')) -and ($env:npm_config_cache -eq (P npm-b))) 'Node choices unaffected by JDK update'

    # Unbound old project: discovery is unchanged and ambiguous roots fail.
    $env:FORGEMCP_TOOL_BINDINGS = $null
    . "$profiles\project-bindings.ps1"
    ExpectFailure { & "$profiles\node-npm.ps1" } 'Expected one authorized Node' 'Legacy ambiguity still rejected'
    SetRoots @('node-a','npm-a')
    & "$profiles\node-npm.ps1"
    Assert ($env:PATH.StartsWith((P node-a)+';')) 'Legacy unique root still works'
    Write-Output "All profile fixture tests passed (PowerShell $($PSVersionTable.PSVersion))."
} finally {
    Set-Location $oldLocation
    if ([IO.Directory]::Exists($base)) { Remove-Item -LiteralPath $base -Recurse -Force }
}

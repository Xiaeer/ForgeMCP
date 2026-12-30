[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$helper = Join-Path $PSScriptRoot '..\environments\project-bindings.ps1'
$lab = Join-Path ([IO.Path]::GetTempPath()) ('forge-binding-' + [guid]::NewGuid().ToString('N'))
$priorBindings = $env:FORGEMCP_TOOL_BINDINGS
$priorRoots = $env:FORGEMCP_TOOL_ROOTS

function Assert-Throws([scriptblock]$action,[string]$message) {
    $failure = $null
    try { & $action | Out-Null } catch { $failure = $_ }
    if (!$failure -or $failure.Exception.Message -notlike "*$message*") {
        throw "Expected failure: $message"
    }
}

try {
    # Apostrophes, space and PowerShell metacharacters stay path data.
    $jdk = Join-Path $lab "JBR '21 [fixture]"
    $sdk = Join-Path $lab 'SDK'
    $gradle = Join-Path $lab 'Gradle'
    $go = Join-Path $lab 'Go'
    foreach ($dir in @("$jdk\bin","$sdk\build-tools","$sdk\platforms","$gradle\caches\modules-2","$gradle\wrapper\dists","$go\bin","$go\src\runtime","$go\pkg\tool")) {
        [IO.Directory]::CreateDirectory($dir) | Out-Null
    }
    foreach ($exe in @('java','javac','jar')) {
        [IO.File]::WriteAllText("$jdk\bin\$exe.exe",'fixture')
    }
    [IO.File]::WriteAllText("$jdk\release",'JAVA_VERSION="21.0.1"')
    [IO.File]::WriteAllText("$go\VERSION",'go1.27.5')
    [IO.File]::WriteAllText("$go\bin\go.exe",'fixture')
    $bindings = @{
        'android-gradle' = @{
            jdk=@{path=$jdk;version='21.0.1'}
            sdk=@{path=$sdk;version=$null}
            gradle=@{path=$gradle;version=$null}
        }
        'go' = @{
            goroot=@{path=$go;version='go1.27.5'}
            gomodcache=@{path=$null;version=$null}
        }
        # Inactive / nonmatching environments have no effect.
        'node-npm' = @{node=@{path='Z:\invalid'};npm=@{path='Z:\invalid'}}
    }
    $definitions = @{
        'android-gradle'=@{
            jdk=@{markers=@('bin\java.exe','bin\javac.exe','bin\jar.exe','release');grants=@('');optional=$false}
            sdk=@{markers=@('build-tools\','platforms\');grants=@('');optional=$false}
            gradle=@{markers=@('caches\modules-2\','wrapper\dists\');grants=@('caches','wrapper\dists');optional=$false}
        }
        'go'=@{
            goroot=@{markers=@('bin\go.exe','VERSION','src\runtime\','pkg\tool\');grants=@('');optional=$false}
            gomodcache=@{markers=@('cache\download\');grants=@('cache\download');optional=$true}
        }
        'node-npm'=@{
            node=@{markers=@('node.exe','npm.cmd');grants=@('');optional=$false}
            npm=@{markers=@('_cacache\');grants=@('');optional=$false}
        }
    }
    $envelope = @{bindings=$bindings;definitions=$definitions}
    $env:FORGEMCP_TOOL_ROOTS = ConvertTo-Json -InputObject @($jdk,$sdk,"$gradle\caches","$gradle\wrapper\dists",$go) -Compress
    $env:FORGEMCP_TOOL_BINDINGS = ConvertTo-Json -InputObject $envelope -Depth 8 -Compress
    . $helper
    if ($env:FORGEMCP_TOOL_BINDINGS) { throw 'Binding data retained in environment' }
    $android = Get-ForgeBinding 'android-gradle'
    if ($android.jdk.path -cne $jdk) { throw 'Selected JDK changed' }
    $goSelection = Get-ForgeBinding 'go'
    if ($null -ne $goSelection.gomodcache.path) { throw 'Go omitted cache not retained' }
    if ($null -ne (Get-ForgeBinding 'rust-cargo')) { throw 'Legacy profile should remain unbound' }
    Assert-Throws { Get-ForgeBinding 'node-npm' } 'not authorized'
    [IO.File]::WriteAllText("$jdk\release",'JAVA_VERSION="25.0.1"')
    Assert-Throws { Get-ForgeBinding 'android-gradle' } 'version changed'
    [IO.File]::WriteAllText("$jdk\release",'JAVA_VERSION="21.0.1"')
    $forgeBindings.bindings.'android-gradle'.jdk.version = $null
    Assert-Throws { Get-ForgeBinding 'android-gradle' } 'version changed'
    $forgeBindings.bindings.'android-gradle'.jdk.version = '21.0.1'
    $env:FORGEMCP_TOOL_ROOTS = ConvertTo-Json -InputObject @("$jdk\bin",$sdk,"$gradle\caches","$gradle\wrapper\dists",$go) -Compress
    Assert-Throws { Get-ForgeBinding 'android-gradle' } 'not authorized'
    $env:FORGEMCP_TOOL_ROOTS = ConvertTo-Json -InputObject @($lab) -Compress
    $null = Get-ForgeBinding 'android-gradle'
    [IO.File]::Delete("$jdk\bin\jar.exe")
    Assert-Throws { Get-ForgeBinding 'android-gradle' } 'unavailable'
    # Native stderr is handled differently by Windows PowerShell and pwsh.
    $native = "$env:WINDIR\System32\cmd.exe"
    $trace = 'echo Error loading java.security file 1>&2 & echo AccessDeniedException: java.security 1>&2 & echo WindowsPath.toRealPath 1>&2'
    $originalError = [Console]::Error
    $capture = New-Object IO.StringWriter
    try {
        [Console]::SetError($capture)
        Invoke-ForgeResolverTool compile $native @('/d','/c','echo Picked up JAVA_TOOL_OPTIONS 1>&2 & exit /b 0')
        foreach ($stage in 'compile','package') {
            Assert-Throws { Invoke-ForgeResolverTool $stage $native @('/d','/c',"$trace & exit /b 1") } "Could not $stage the Java path resolver. Possible JDK-8352728. Select JBRSDK 25.0.5.1"
        }
        foreach ($other in 'echo AccessDeniedException: java.security 1>&2','echo Error loading java.security file 1>&2',$trace.Replace('WindowsPath.toRealPath','Other')) {
            $failure = $null
            try { Invoke-ForgeResolverTool package $native @('/d','/c',"$other & exit /b 1") } catch { $failure=$_.Exception.Message }
            if ($failure -ne 'Could not package the Java path resolver.') { throw 'Unexpected JDK diagnosis' }
        }
        if (!$capture.ToString().Contains('Picked up JAVA_TOOL_OPTIONS') -or !$capture.ToString().Contains('WindowsPath.toRealPath')) {
            throw 'Native diagnostics lost'
        }
    } finally {
        [Console]::SetError($originalError)
        $capture.Dispose()
    }
    'PASS JDK-8352728 startup diagnostics and ordinary native stderr'
    # Exercise the same bootstrap file that the helper embeds.
    $bootstrap = [ScriptBlock]::Create([IO.File]::ReadAllText((Join-Path $PSScriptRoot '..\environments\shell-bootstrap.ps1')))
    $env:FORGEMCP_BINDING_HELPER = [IO.File]::ReadAllText($helper)
    $env:FORGEMCP_TOOL_BINDINGS = ConvertTo-Json -InputObject $envelope -Depth 8 -Compress
    $env:FORGEMCP_TOOL_ROOTS = ConvertTo-Json -InputObject @($lab) -Compress
    $env:FORGEMCP_TOOL_SETUP = 'go,custom'
    $env:FORGEMCP_STEP_0 = 'if (Test-Path Env:FORGEMCP_STEP_*) { throw "Leaked step" }; $null = Get-ForgeBinding "go"; $env:FIXTURE_ORDER = "go"'
    $env:FORGEMCP_STEP_1 = 'if ($env:FIXTURE_ORDER -ne "go") { throw "Wrong order" }; $env:FIXTURE_ORDER = "done"'
    $env:FORGEMCP_POWERSHELL_COMMAND = @'
if ($env:FIXTURE_ORDER -ne 'done' -or (Test-Path Env:FORGEMCP_STEP_*)) { throw 'Setup step transport failed' }
if ($env:FORGEMCP_TOOL_BINDINGS -or $env:FORGEMCP_BINDING_HELPER -or $env:FORGEMCP_TOOL_ROOTS -or $env:FORGEMCP_TOOL_SETUP) { throw 'Private binding data leaked to user command' }
if (Get-Command Get-ForgeBinding -ErrorAction SilentlyContinue) {
    # Test script already loaded this helper in an enclosing scope, so only
    # ensure no local launcher binding data exists in this user script.
    if (Get-Variable forgeBindings -Scope 1 -ErrorAction SilentlyContinue) { throw 'Binding object still present in launcher' }
}
'bootstrap-ok'
'@
    if ((& $bootstrap) -cne 'bootstrap-ok') { throw 'Native bootstrap did not reach user command' }
    $env:FORGEMCP_POWERSHELL_COMMAND = "'read-only-bootstrap-ok'"
    if ((& $bootstrap) -cne 'read-only-bootstrap-ok') { throw 'Read-only bootstrap did not reach user command' }
    'Project binding helper and native bootstrap tests passed.'
} finally {
    $env:FORGEMCP_TOOL_BINDINGS = $priorBindings
    $env:FORGEMCP_TOOL_ROOTS = $priorRoots
    if ([IO.Directory]::Exists($lab)) { [IO.Directory]::Delete($lab,$true) }
}

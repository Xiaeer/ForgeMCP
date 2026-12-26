if (![IO.File]::Exists("$PWD\Cargo.toml")) { return }
$roots = $env:FORGEMCP_TOOL_ROOTS | ConvertFrom-Json
$binding = Get-ForgeBinding 'rust-cargo'
if ($binding) { $rust = @($binding.rust.path) }
else {
    $rust = @($roots | Where-Object {
        [IO.File]::Exists("$_\bin\rustc.exe") -and [IO.File]::Exists("$_\bin\cargo.exe") -and
        [IO.Directory]::Exists("$_\lib\rustlib\x86_64-pc-windows-msvc\lib")
    })
}
if ($rust.Count -ne 1) { throw 'Expected one authorized Rust MSVC toolchain (rustc --print sysroot).' }

if ($env:RC_PATH -notmatch '^[A-Za-z]:[\\/]' -or ![IO.File]::Exists($env:RC_PATH)) {
    $env:RC_PATH = $null
    foreach ($dir in $env:PATH.Split(';')) {
        if ($dir -match '^[A-Za-z]:[\\/]' -and [IO.File]::Exists("$dir\rc.exe")) {
            $env:RC_PATH = "$dir\rc.exe"
            break
        }
    }
}
$env:PATH = "$($rust[0])\bin;$env:PATH"
$env:CARGO_NET_OFFLINE = 'true'
$env:CARGO_HOME = Join-Path $env:FORGEMCP_TOOL_HOME 'cargo'

# Import only index and cache, never host Cargo credentials or config.
foreach ($name in 'index','cache') {
    $child = "registry\$name"
    if ($binding) {
        $dirs = @()
        if ($binding.cargo.path) { $dirs = @(Join-Path $binding.cargo.path $child) }
    } else {
        $dirs = @(foreach ($r in $roots) {
            if ($r -like "*\$child") { $r }
            elseif ([IO.Directory]::Exists("$r\$child")) { "$r\$child" }
        })
    }
    if ($dirs.Count -gt 1) { throw "Multiple authorized Cargo $child directories." }
    if ($dirs.Count -eq 0) { continue }
    & "$env:SystemRoot\System32\robocopy.exe" $dirs[0] "$env:CARGO_HOME\$child" /S /XJ /R:0 /W:0 /COPY:DT /DCOPY:DT /NFL /NDL /NJH /NJS /NP | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "Cannot import Cargo $child (robocopy $LASTEXITCODE)." }
    $global:LASTEXITCODE = 0
}

if (![IO.File]::Exists("$PWD\go.mod") -and ![IO.File]::Exists("$PWD\go.work")) { return }
$roots = $env:FORGEMCP_TOOL_ROOTS | ConvertFrom-Json
$sdk = @($roots | Where-Object {
    [IO.File]::Exists("$_\bin\go.exe") -and [IO.File]::Exists("$_\VERSION") -and
    [IO.Directory]::Exists("$_\src\runtime") -and [IO.Directory]::Exists("$_\pkg\tool")
})
if ($sdk.Count -ne 1) { throw 'Expected exactly one authorized Go installation (GOROOT).' }
$env:GOROOT = $sdk[0]
$env:PATH = "$env:GOROOT\bin;$env:PATH"
$env:GOENV = 'off'
$env:GOTOOLCHAIN = 'local'
$env:GOFLAGS = '-buildvcs=false'
$env:GOVCS = '*:off'
$env:GOPATH = Join-Path $env:FORGEMCP_TOOL_HOME 'go'
$env:GOCACHE = Join-Path $env:GOPATH 'build'
$env:GOMODCACHE = Join-Path $env:GOPATH 'pkg\mod'

# Use the read-only download tree as a file proxy. Go takes locks and
# extracts modules only in the project's own writable module cache.
$downloads = @(foreach ($root in $roots) {
    if ($root -like '*\cache\download') { $root }
    elseif ([IO.Directory]::Exists("$root\cache\download")) { "$root\cache\download" }
})
if ($downloads.Count -gt 1) { throw 'Multiple authorized Go module download caches.' }
$env:GOPROXY = 'off'
if ($downloads.Count -eq 1) {
    $env:GOPROXY = ([Uri]::new($downloads[0])).AbsoluteUri.Replace(',', '%2C')
}

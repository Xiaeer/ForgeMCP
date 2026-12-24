if (![IO.File]::Exists("$PWD\package.json")) { return }
$roots = $env:FORGEMCP_TOOL_ROOTS | ConvertFrom-Json
$node = @($roots | Where-Object { [IO.File]::Exists("$_\node.exe") -and [IO.File]::Exists("$_\npm.cmd") })
$cache = @($roots | Where-Object { [IO.Directory]::Exists("$_\_cacache") })
if ($node.Count -ne 1) { throw 'Expected one authorized Node.js installation.' }
if ($cache.Count -ne 1) { throw 'Expected one authorized offline npm cache with _cacache.' }
$env:PATH = "$($node[0]);$env:PATH"
$env:npm_config_offline = 'true'
$env:npm_config_audit = 'false'
$env:npm_config_fund = 'false'
$env:npm_config_cache = $cache[0]
$env:npm_config_logs_dir = Join-Path $env:HOME 'npm-logs'
$env:npm_config_prefix = Join-Path $env:FORGEMCP_TOOL_HOME 'npm'

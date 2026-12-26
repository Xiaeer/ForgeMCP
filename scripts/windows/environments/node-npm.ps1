if (![IO.File]::Exists("$PWD\package.json")) { return }
$roots = $env:FORGEMCP_TOOL_ROOTS | ConvertFrom-Json
$binding = Get-ForgeBinding 'node-npm'
if ($binding) {
    $node = @($binding.node.path)
    $cache = @($binding.npm.path)
} else {
    $node = @($roots | Where-Object { [IO.File]::Exists("$_\node.exe") -and [IO.File]::Exists("$_\npm.cmd") })
    $cache = @($roots | Where-Object { [IO.Directory]::Exists("$_\_cacache") })
}
if ($node.Count -ne 1) { throw 'Expected one authorized Node.js installation.' }
if ($cache.Count -ne 1) { throw 'Expected one authorized offline npm cache with _cacache.' }
$env:PATH = "$($node[0]);$env:PATH"
$env:npm_config_offline = 'true'
$env:npm_config_audit = 'false'
$env:npm_config_fund = 'false'
$env:npm_config_cache = $cache[0]
$env:npm_config_logs_dir = Join-Path $env:HOME 'npm-logs'
$env:npm_config_prefix = Join-Path $env:FORGEMCP_TOOL_HOME 'npm'

# Vite's esbuild config bundler enumerates inaccessible ancestors.
$config = @('js','mjs','ts','cjs','mts','cts') | Where-Object {
    [IO.File]::Exists("$PWD\vite.config.$_")
} | Select-Object -First 1
if ($config -notin @('ts','mts','mjs','js')) { return }
$hook = Join-Path $env:HOME 'forge-vite.cjs'
$source = @'
const [,cli,command, ...args] = process.argv;
if (command !== 'build' || !/[\\/]node_modules[\\/]vite[\\/]bin[\\/]vite\.js$/i.test(cli)) return;
if (args.some(arg => /^(?:--config(?:Loader|-loader)?|-c)(?:=|$)/.test(arg))) return;
if (args[0] && !args[0].startsWith('-') && args[0] !== '.') return;
const fs = require('node:fs');
const path = require('node:path');
try {
  const pkg = JSON.parse(fs.readFileSync(path.join(path.dirname(cli), '..', 'package.json'), 'utf8'));
  // Runner arrived in 6.1. Vite 8 replaced the esbuild config bundler.
  const [major, minor] = pkg.version.split('.').map(Number);
  if (pkg.name !== 'vite' || !(major === 7 || (major === 6 && minor >= 1))) return;
  if (fs.existsSync('vite.config.js') &&
      JSON.parse(fs.readFileSync('package.json', 'utf8')).type !== 'module') return;
} catch {
  return; // Leave invalid or unrecognized installations to Vite's own diagnostics.
}
process.argv.splice(3, 0, '--configLoader', 'runner');
'@
[IO.File]::WriteAllText($hook, $source, [Text.UTF8Encoding]::new($false))
$env:NODE_OPTIONS = ($env:NODE_OPTIONS + ' --require="' + $hook.Replace('\','/') + '"').Trim()

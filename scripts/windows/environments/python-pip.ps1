$relative = $env:FORGEMCP_PYTHON_CWD
if ($null -ne $relative) { Remove-Item -LiteralPath Env:FORGEMCP_PYTHON_CWD }
$matched = $false
foreach ($marker in 'pyproject.toml','requirements.txt','setup.py','setup.cfg','Pipfile','poetry.lock','uv.lock') {
    if ([IO.File]::Exists([IO.Path]::Combine($PWD.Path,$marker))) { $matched = $true; break }
}
if (!$matched) { return }
$binding = Get-ForgeBinding 'python-pip'
if (!$binding) { throw 'Select a CPython installation in project settings.' }
if (!$relative -or !$venvSource -or !$env:FORGEMCP_TOOL_HOME) { throw 'Missing private Python setup data.' }

$env:PYTHONNOUSERSITE = '1'
$env:PYTHONUTF8 = '1'
$env:PIP_CONFIG_FILE = 'nul'
$env:PIP_NO_INDEX = '1'
$env:PIP_DISABLE_PIP_VERSION_CHECK = '1'
$env:PIP_NO_INPUT = '1'
$env:PIP_REQUIRE_VIRTUALENV = '1'
# pip splits PIP_FIND_LINKS on whitespace. A file URI preserves one literal
# directory, including spaces and non-ASCII characters.
if ($binding.wheels.path) {
    $env:PIP_FIND_LINKS = ([Uri]::new($binding.wheels.path)).AbsoluteUri
} elseif ($null -ne $env:PIP_FIND_LINKS) { Remove-Item -LiteralPath Env:PIP_FIND_LINKS }

# Run only the embedded bootstrap with the bound executable. -I -S keeps
# project modules and the base installation's site-packages out of setup.
$base = $binding.python.path
$bootstrap = [IO.Path]::Combine($env:HOME,'forge_venv.py')
[IO.File]::WriteAllText($bootstrap,$venvSource,[Text.UTF8Encoding]::new($false))
try {
    $name = & "$base\python.exe" -I -B -S $bootstrap $base $relative
} catch { throw 'Could not start the selected CPython installation.' }
if ($LASTEXITCODE -ne 0 -or $name -isnot [string] -or $name -cnotmatch '\A[a-f0-9]{24}-[a-f0-9]{8}\z') {
    throw "Private Python setup failed (exit $LASTEXITCODE). Check CPython, venv and ensurepip."
}
$env:VIRTUAL_ENV = "$env:FORGEMCP_TOOL_HOME\python\$name"
$env:PIP_CACHE_DIR = "$env:VIRTUAL_ENV\pip-cache"
$env:PYTHONPYCACHEPREFIX = "$env:VIRTUAL_ENV\pycache"
$env:PATH = "$env:VIRTUAL_ENV\Scripts;$env:PATH"

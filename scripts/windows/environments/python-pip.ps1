# Binding-only release. Never let PATH silently select a different interpreter
# while the per-project virtual environment is unavailable.
foreach ($marker in 'pyproject.toml','requirements.txt','setup.py','setup.cfg','Pipfile','poetry.lock','uv.lock') {
    if (![IO.File]::Exists([IO.Path]::Combine($PWD.Path,$marker))) { continue }
    if (!(Get-ForgeBinding 'python-pip')) { throw 'Select a CPython installation in project settings.' }
    throw 'Python binding verified. This build only supports binding. Disable Python / pip to run ordinary shell commands.'
}

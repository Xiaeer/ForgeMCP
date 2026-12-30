$code = $env:FORGEMCP_POWERSHELL_COMMAND
Remove-Item -LiteralPath Env:FORGEMCP_POWERSHELL_COMMAND
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$ErrorActionPreference = 'Stop'
# ProcessContainer rewrites TEMP and TMP to deeply nested package paths.
# HOME is already unique to this invocation and writable by this role.
$env:TEMP = $env:HOME
$env:TMP = $env:HOME
$env:TMPDIR = $env:HOME
# Local initialization runs in the same container as the write command.
$check = 'if (!$?) { if ($LASTEXITCODE) { exit $LASTEXITCODE }; exit 1 }'
if ($env:FORGEMCP_TOOL_SETUP) {
    $bindingHelper = $env:FORGEMCP_BINDING_HELPER
    Remove-Item -LiteralPath Env:FORGEMCP_BINDING_HELPER
    . ([ScriptBlock]::Create($bindingHelper))
    Remove-Variable bindingHelper
    # Remove all step sources before the first profile can launch a child.
    # Passing $null to SetEnvironmentVariable can leave an empty entry on PS 7.
    & {
        $names = $env:FORGEMCP_TOOL_SETUP.Split(',')
        Remove-Item -LiteralPath Env:FORGEMCP_TOOL_SETUP
        $pythonScripts = $null
        $sources = [string[]]::new($names.Length)
        for ($i = 0; $i -lt $names.Length; $i++) {
            $key = 'FORGEMCP_STEP_' + $i
            $sources[$i] = [Environment]::GetEnvironmentVariable($key)
            Remove-Item -LiteralPath "Env:$key"
            if ([string]::IsNullOrWhiteSpace($sources[$i])) { throw 'Missing ForgeMCP setup step' }
        }
        for ($i = 0; $i -lt $names.Length; $i++) {
            $name = $names[$i]
            # A successful ScriptBlock invocation resets $? even if the last
            # native program failed. Check inside the block. A profile can return
            # early when its marker is absent. Legacy snapshots retain exit codes.
            $status = if ($name -eq 'legacy') { $check } else { 'if (!$?) { throw ''Initialization failed'' }' }
            try {
                $step = [ScriptBlock]::Create($sources[$i] + [Environment]::NewLine + $status)
            } catch {
                throw "ForgeMCP setup $($name): invalid PowerShell syntax"
            }
            try { & $step } catch { throw "ForgeMCP setup $($name): $($_.Exception.Message)" }
            # Other profiles can prepend a directory containing python.exe.
            # Keep the selected interpreter first, preserving custom overrides.
            if ($name -eq 'python-pip' -and $env:VIRTUAL_ENV) {
                $pythonScripts = "$env:VIRTUAL_ENV\Scripts"
            }
            if ($pythonScripts -and $name -ne 'custom' -and $env:PATH.Split(';')[0] -ne $pythonScripts) {
                $env:PATH = "$pythonScripts;" + (($env:PATH.Split(';') -ne $pythonScripts) -join ';')
            }
        }
    }
    if ($null -ne $env:FORGEMCP_TOOL_ROOTS) { Remove-Item -LiteralPath Env:FORGEMCP_TOOL_ROOTS }
    Remove-Variable forgeBindings
    Remove-Item Function:Get-ForgeBinding,Function:Get-ForgeToolVersion,Function:Invoke-ForgeResolverTool
}
& ([ScriptBlock]::Create($code + [Environment]::NewLine + $check))

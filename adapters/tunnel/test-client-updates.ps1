#Requires -Version 7.0
# Isolated state, synthetic credentials and a local-only download boundary.
# Optionally supply both hash-pinned official ZIPs for a real migration test.
[CmdletBinding()]
param([string]$PriorArchive,[string]$BaselineArchive)
if ([bool]$PriorArchive -ne [bool]$BaselineArchive) { throw 'Supply both official client archives.' }
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (!$IsWindows -or ([Security.Principal.WindowsPrincipal]::new(
    [Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal Windows account.'
}
$parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-compat-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $parent $name
[void][IO.Directory]::CreateDirectory($lab)
$issuer = [Security.Cryptography.RSA]::Create(3072)
$utf8 = [Text.UTF8Encoding]::new($false)
function Assert-Result([bool]$Condition, [string]$Label) {
  if (!$Condition) { throw "Failed client update check: $Label" }
}
function New-TestRelease([string]$Version, [bool]$Bad) {
  $src = Join-Path $lab 'fixture.cs'
  $exe = Join-Path $lab 'tunnel-client.exe'
  $message = if ($Bad) { 'wrong' } else { 'forgemcp-gateway' }
  [IO.File]::WriteAllText($src,(@'
using System;
class Fixture {
  static int Main(string[] args) {
    if (args[0] == "profiles") { Console.WriteLine("[{\"name\":\"PROFILE\"}]"); return 0; }
    if (args[0] == "init") { Console.WriteLine("VERSION"); return 0; }
    if (args[0] == "doctor" || args[0] == "run") {
      foreach (var name in new string[] {"HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","NO_PROXY","CONTROL_PLANE_HTTP_PROXY",
              "TUNNEL_CLIENT_HTTP_PROXY","MCP_HTTP_PROXY","HARPOON_HTTP_PROXY"})
        if (!String.IsNullOrEmpty(Environment.GetEnvironmentVariable(name))) return 50;
      int index = Array.IndexOf(args,"--control-plane.http-proxy");
      Console.WriteLine(args[0] + "=" + (index < 0 ? "DIRECT" : args[index+1]));
      if (index >= 0 && args[index+1] == "http://fail.invalid") return 51;
      return 0;
    }
    return 49;
  }
}
'@).Replace('PROFILE',$message).Replace('VERSION',$Version),$utf8)
  & (Join-Path $env:windir 'Microsoft.NET\Framework64\v4.0.30319\csc.exe') /nologo /target:exe "/out:$exe" $src
  Assert-Result ($LASTEXITCODE -eq 0) 'test client compiled'
  $archive = Join-Path $lab "test-$Version.zip"
  Compress-Archive -LiteralPath $exe -DestinationPath $archive
  return @{version=$Version;clientSha256=(Get-FileHash -LiteralPath $exe).Hash;archiveSha256=(Get-FileHash -LiteralPath $archive).Hash}
}
function Set-TestFeed([int]$Serial, [array]$Releases, [int]$Age = 600, [string]$Forge = '4.0.0', [switch]$Tamper) {
  $body = @{format=1;forgeVersion=$Forge;serial=$Serial;expiresUnix=[DateTimeOffset]::UtcNow.ToUnixTimeSeconds()+$Age;releases=$Releases}
  $bytes = $utf8.GetBytes(($body | ConvertTo-Json -Compress -Depth 6))
  $sig = $issuer.SignData($bytes,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)
  if ($Tamper) { $sig[0] = $sig[0] -bxor 1 }
  $doc = @{payload=[Convert]::ToBase64String($bytes);signature=[Convert]::ToBase64String($sig)} | ConvertTo-Json -Compress
  [IO.File]::WriteAllText((Join-Path $lab 'feed.json'),$doc,$utf8)
}
function Test-ClientStartup([bool]$Allowed) {
  # Stop before the credential or any hosted operation is reached.
  $startup = & pwsh -NoProfile -NonInteractive -File $entry 2>&1
  $exitCode = $LASTEXITCODE
  if ($Allowed) {
    Assert-Result ($exitCode -eq 0 -and $startup -contains 'TEST_REACHED_SECRET_GATE') 'trusted client reaches secret gate'
  } else {
    Assert-Result ($exitCode -ne 0 -and $startup -contains 'FORGEMCP_TUNNEL_CLIENT_REJECTED' -and
      $startup -notcontains 'TEST_REACHED_SECRET_GATE') 'unapproved legacy client rejected before opening the credential'
  }
}
function Invoke-UpdateFixture([string[]]$Arguments, [switch]$Reject) {
  $result = & pwsh -NoProfile -NonInteractive -File $entry @Arguments 2>&1
  if (($LASTEXITCODE -ne 0) -ne [bool]$Reject) {
    throw "Unexpected result from $($Arguments[0]): $($result -join ' ')"
  }
  if (!$Reject) {return $result}
}
function Test-ProxyLaunch([string]$Servers, [string]$Bypass, [string]$Expected) {
  # Only run the synthetic executable. Replace the OS query in a private
  # launcher copy so the test never looks at a real proxy or PAC URL.
  if ($PriorArchive -or (Get-FileHash -LiteralPath $client).Hash -ine $base.clientSha256) { throw 'Expected test client' }
  $probe = Join-Path $lab 'proxy-probe.ps1'
  $lookup = '[ForgeMcp.TunnelSystemProxy]::Resolve($target.AbsoluteUri)'
  Assert-Result ($isolated.Split($lookup,[StringSplitOptions]::None).Count -eq 2) 'proxy lookup boundary'
  $fixture = $isolated.Replace($lookup,"@('$Servers','$Bypass')")
  $inject = @'
  foreach ($name in @('http_proxy','HTTPS_PROXY','all_proxy','NO_PROXY','CONTROL_PLANE_HTTP_PROXY',
      'TUNNEL_CLIENT_HTTP_PROXY','MCP_HTTP_PROXY','HARPOON_HTTP_PROXY')) {
    [Environment]::SetEnvironmentVariable($name,'http://ignored.invalid:81')
  }
'@
  [IO.File]::WriteAllText($probe,$fixture.Replace($gate,$inject+[Environment]::NewLine+$gate),$utf8)
  $result = & pwsh -NoProfile -NonInteractive -File $probe 2>&1
  if (!$Expected) {
    Assert-Result ($LASTEXITCODE -ne 0 -and $result -contains 'FORGEMCP_TUNNEL_PROXY_REJECTED' -and
        !($result -match '^(doctor|run)=')) 'unsupported proxy stops before client startup'
  } elseif ($Expected -eq 'http://fail.invalid') {
    Assert-Result ($LASTEXITCODE -ne 0 -and $result -contains "doctor=$Expected" -and
        $result -contains 'FORGEMCP_TUNNEL_PROXY_CONNECTION_FAILED' -and
        !($result -match '^(doctor=DIRECT|run=)')) 'proxy failure stops without retrying directly'
  } else {
    Assert-Result ($LASTEXITCODE -eq 0 -and $result -contains "doctor=$Expected" -and
        $result -contains "run=$Expected") "same proxy for doctor and run ($Expected)"
  }
}
function Test-ConnectionEdit {
  $original = [IO.File]::ReadAllText($config)
  $view = Invoke-UpdateFixture @('-ConnectionSettings') | ConvertFrom-Json -AsHashtable
  Assert-Result ($view.Count -eq 5 -and $view.tunnelId -ceq $fakeId -and $view.current -ceq '1.0.0' -and
    $view.proxyMode -ceq 'system' -and !$view.proxyUrl -and $view.configHash -eq (Get-FileHash $config).Hash) 'safe edit fields'
  Test-ProxyLaunch 'http=one:80;https=two:7890' '' 'http://two:7890'
  Test-ProxyLaunch 'fail.invalid:80' '' 'http://fail.invalid'
  Test-ProxyLaunch '127.0.0.1:8888' '<local>;*.openai.com:443' 'DIRECT'
  Test-ProxyLaunch '' '' 'DIRECT'
  Test-ProxyLaunch 'socks5://unsupported:8080' '' ''
  $edit = @('-ConfigureConnection','-Force','-TunnelId',$fakeId,'-KeepApiKey','-ExpectedConfigHash',$view.configHash)
  Invoke-UpdateFixture ($edit + @('-ProxyMode','manual')) -Reject
  Invoke-UpdateFixture ($edit + @('-ProxyMode','direct','-ProxyUrl','http://ignored.invalid')) -Reject
  Assert-Result ([IO.File]::ReadAllText($config) -ceq $original) 'rejected proxy edits are not committed'
  $profiles = Join-Path $state 'profiles'
  $sentinel = Join-Path $profiles 'test.marker'
  [IO.File]::WriteAllText($sentinel,'unchanged')
  $null = Invoke-UpdateFixture ($edit + @('-ProxyMode','manual','-ProxyUrl','https://manual.invalid:7890'))
  Test-ProxyLaunch 'socks5://unused:8080' '' 'https://manual.invalid:7890'
  Invoke-UpdateFixture ($edit + @('-ProxyMode','direct')) -Reject
  $edit[-1] = (Get-FileHash $config).Hash
  $null = Invoke-UpdateFixture ($edit + @('-ProxyMode','direct'))
  Test-ProxyLaunch 'socks5://unused:8080' '' 'DIRECT'
  Assert-Result ((Test-Path -LiteralPath $sentinel) -and (Get-FileHash $key).Hash -eq $before) 'proxy edit preserved profile and credential'
  $direct = (Get-FileHash $config).Hash
  $lockedKey = [IO.File]::Open($key,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
  try {
    $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry -ConfigureConnection -TunnelId $fakeId -ExpectedConfigHash $direct -Force -ProxyMode system -ReadKeyFromStdin 2>&1
    Assert-Result ($LASTEXITCODE -ne 0 -and (Get-FileHash $config).Hash -eq $direct -and
      (Get-FileHash $key).Hash -eq $before) 'failed credential replacement restores prior proxy and credential'
  } finally { $lockedKey.Dispose() }
  $legacy = $original | ConvertFrom-Json -AsHashtable
  $legacy.version = 7
  $legacy.connection.Remove('proxyMode')
  foreach ($mode in 'direct','manual') {
    $legacy.connection.proxyUrl = if ($mode -eq 'manual') { 'http://localhost:3128' } else { '' }
    [IO.File]::WriteAllText($config,($legacy | ConvertTo-Json -Depth 5),$utf8)
    $digest = (Get-FileHash $config).Hash
    $view = Invoke-UpdateFixture @('-ConnectionSettings') | ConvertFrom-Json
    Assert-Result ($view.proxyMode -ceq $mode -and $view.proxyUrl -ceq $legacy.connection.proxyUrl -and
        (Get-FileHash $config).Hash -eq $digest) 'read old configuration without changing it'
  }
  $edit[-1] = $digest
  $edit[3] = 'tunnel_' + ('1'*32)
  $null = Invoke-UpdateFixture ($edit + @('-ProxyMode','system'))
  $new = [IO.File]::ReadAllText($config) | ConvertFrom-Json
  Assert-Result ($new.version -eq 8 -and $new.connection.tunnelId -eq $edit[3] -and
    !(Test-Path -LiteralPath $sentinel) -and (Get-FileHash $key).Hash -eq $before) 'new ID regenerates profile and retains encrypted key'
  $edit[-1] = (Get-FileHash $config).Hash
  $edit[3] = $fakeId
  $null = Invoke-UpdateFixture ($edit + @('-ProxyMode','system'))
  Write-Host 'PASS proxy selection, clean client environment, stale edits, profile reuse, retained key and version 7 migration'
}
try {
  $entry = Join-Path $lab 'start-forgemcp-tunnel.ps1'
  $source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'start-forgemcp-tunnel.ps1'))
  $location = '[Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)'
  Assert-Result ($source.Split($location,[StringSplitOptions]::None).Count -eq 5) 'isolated state locations'
  $gate = '  try { $effectiveProxy = Resolve-TunnelProxy $connection }'
  Assert-Result ($source.Split($gate,[StringSplitOptions]::None).Count -eq 2) 'secret gate'
  $isolated = $source.Replace($location,'$PSScriptRoot')
  $source = $source.Substring(0,$source.IndexOf($gate,[StringComparison]::Ordinal)) + @'
  if (!$clientLease.CanRead) { throw 'Client was not held open before the secret gate.' }
  Write-Output 'TEST_REACHED_SECRET_GATE'
} finally {
  if ($null -ne $clientLease) { $clientLease.Dispose() }
  $lock.Dispose()
}
'@
  [IO.File]::WriteAllText($entry,$source.Replace($location,'$PSScriptRoot'),$utf8)
  [IO.File]::WriteAllText((Join-Path $lab 'invoke-core.ps1'),"throw 'No gateway in an update test.'",$utf8)
  $methods = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'client-updates.ps1'))
  $transport = @'
function Receive-ClientBytes([uri]$Uri,[int]$Limit) {
  $path = if ($Limit -eq 65536) { 'feed.json' } else { 'test-' + $Uri.Segments[-2].Trim('v','/') + '.zip' }
  return ,[IO.File]::ReadAllBytes((Join-Path $PSScriptRoot $path))
}
'@
  $begin = $methods.IndexOf('function Receive-ClientBytes')
  $finish = $methods.IndexOf('function Get-ClientReleases')
  Assert-Result ($finish -gt $begin -and $begin -gt 0) 'fixture boundary'
  [IO.File]::WriteAllText((Join-Path $lab 'client-updates.ps1'),$methods.Substring(0,$begin)+$transport+[Environment]::NewLine+$methods.Substring($finish),$utf8)
  if ($PriorArchive) {
    $shipped = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'client-compatibility.json')) | ConvertFrom-Json -AsHashtable
    $base = $shipped.prior[0]
    $next = $shipped.baseline
    Assert-Result ((Get-FileHash -LiteralPath $PriorArchive).Hash -ieq $base.archiveSha256) 'prior ZIP'
    Assert-Result ((Get-FileHash -LiteralPath $BaselineArchive).Hash -ieq $next.archiveSha256) 'current ZIP'
    $zip = [IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath $PriorArchive).Path)
    try { [IO.Compression.ZipFileExtensions]::ExtractToFile($zip.GetEntry('tunnel-client.exe'),(Join-Path $lab 'tunnel-client.exe'),$false) }
    finally { $zip.Dispose() }
    Copy-Item -LiteralPath $BaselineArchive -Destination (Join-Path $lab "test-$($next.version).zip")
    $policy = @{baseline=$base;publicKey='';endpoint='';forgeVersion=$shipped.forgeVersion}
  } else {
    $next = New-TestRelease '1.0.1' $false
    $bad = New-TestRelease '1.0.2' $true
    $base = New-TestRelease '1.0.0' $false
    $policy = @{baseline=$base;publicKey=[Convert]::ToBase64String($issuer.ExportSubjectPublicKeyInfo());endpoint='https://example.invalid/manifest';forgeVersion='4.0.0'}
  }
  [IO.File]::WriteAllText((Join-Path $lab 'client-compatibility.json'),($policy | ConvertTo-Json -Depth 5),$utf8)
  $fakeId = 'tunnel_' + ('0'*32)
  # A Windows caller can provide a minimal environment without the optional OS variable.
  $previousOS = $env:OS
  try {
    Remove-Item Env:OS -ErrorAction SilentlyContinue
    $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry -ConfigureConnection -TunnelClientPath (Join-Path $lab 'tunnel-client.exe') -TunnelId $fakeId -ReadKeyFromStdin
    Assert-Result ($LASTEXITCODE -eq 0) 'private fixture setup without OS environment variable'
  } finally {
    if ($null -ne $previousOS) { $env:OS = $previousOS }
  }
  $state = Join-Path $lab 'ForgeMCP-TunnelAdapter-v4\state'
  $key = Join-Path $state 'control-plane-api-key.dpapi'
  $client = Join-Path $state 'client\tunnel-client.exe'
  $config = Join-Path $state 'config.json'
  $before = (Get-FileHash -LiteralPath $key).Hash
  Test-ClientStartup $true
  if ($PriorArchive) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'client-compatibility.json') -Destination $lab -Force
    Test-ClientStartup $true
    $result = Invoke-UpdateFixture @('-CheckClientUpdate') | ConvertFrom-Json
    Assert-Result ($result.current -eq $base.version -and $result.latest -eq $next.version) 'real upgrade available'
    $null = Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion',$next.version)
    Assert-Result ((Get-FileHash -LiteralPath $client).Hash -eq $next.clientSha256) 'real candidate hash'
    $status = Invoke-UpdateFixture @('-ClientStatus') | ConvertFrom-Json
    Assert-Result ($status.previous -eq $base.version -and $status.current -eq $next.version -and $status.localOnly) 'offline rollback status'
    $null = Invoke-UpdateFixture @('-RollbackClient','-ExpectedVersion',$base.version)
    Assert-Result ((Get-FileHash -LiteralPath $client).Hash -eq $base.clientSha256 -and (Get-FileHash -LiteralPath $key).Hash -eq $before) 'real client rollback preserves credential'
    Write-Host "PASS official $($base.version) to $($next.version) and back with the original local profile and unchanged DPAPI credential"
    return
  }
  Test-ConnectionEdit
  # Older launchers could pin an arbitrary executable in their own config.
  # Simulate that legacy state by changing the test trust list only.
  $policyFile = Join-Path $lab 'client-compatibility.json'
  $originalExe = [IO.File]::ReadAllBytes($client)
  try {
    [IO.File]::AppendAllText($client,'damaged')
    Test-ClientStartup $false
  } finally { [IO.File]::WriteAllBytes($client,$originalExe) }
  $replacement = $policy.Clone()
  $replacement.baseline = $next
  [IO.File]::WriteAllText($policyFile,($replacement | ConvertTo-Json -Depth 5),$utf8)
  Test-ClientStartup $false
  [IO.File]::WriteAllText($policyFile,($policy | ConvertTo-Json -Depth 5),$utf8)
  $lock = [IO.File]::Open((Join-Path $state 'launcher.lock'),[IO.FileMode]::Open,[IO.FileAccess]::ReadWrite,[IO.FileShare]::Read)
  try { Invoke-UpdateFixture @('-ClientStatus') -Reject }
  finally { $lock.Dispose() }
  $wrongExe = Join-Path $lab 'unverified.exe'
  [IO.File]::Copy((Join-Path $lab 'tunnel-client.exe'),$wrongExe)
  [IO.File]::AppendAllText($wrongExe,'modified')
  $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry -ConfigureConnection -TunnelClientPath $wrongExe -TunnelId $fakeId -Force -ReadKeyFromStdin 2>&1
  Assert-Result ($LASTEXITCODE -ne 0 -and (Get-FileHash -LiteralPath $key).Hash -eq $before -and
    (Get-FileHash -LiteralPath $client).Hash -eq $base.clientSha256) 'manual EXE rejected without changing client or credential'
  Set-TestFeed 1 @($next,$next)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  $earlier = $next.Clone()
  $earlier.version = '0.9.9'
  Set-TestFeed 1 @($earlier)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 1 @($next) -Tamper
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 1 @($next) -Age -10
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 1 @($next) -Forge '9.9.9'
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 2 @($next)
  $report = Invoke-UpdateFixture @('-CheckClientUpdate') | ConvertFrom-Json
  Assert-Result ($report.current -eq '1.0.0' -and $report.latest -eq '1.0.1') 'correct candidate'
  $conflict = $bad.Clone()
  $conflict.version = $next.version
  Set-TestFeed 3 @($conflict)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 2 @($bad)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Set-TestFeed 1 @($bad)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion','1.0.2') -Reject
  $zipPath = Join-Path $lab 'test-1.0.1.zip'
  $saved = [IO.File]::ReadAllBytes($zipPath)
  [IO.File]::AppendAllText($zipPath,'modified')
  Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion','1.0.1') -Reject
  Assert-Result ((Get-FileHash -LiteralPath $client).Hash -eq $base.clientSha256) 'damaged archive rejected before switching'
  [IO.File]::WriteAllBytes($zipPath,$saved)
  $null = Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion','1.0.1')
  Assert-Result ((Get-FileHash -LiteralPath $client).Hash -eq $next.clientSha256) 'compatible update'
  Test-ClientStartup $true
  $catalog = Join-Path $state 'client-cache\catalog-4.0.0.json'
  $pinned = [IO.File]::ReadAllText($catalog)
  try {
    Set-TestFeed 2 @($next,$bad) -Age -60
    [IO.File]::WriteAllText($catalog,[IO.File]::ReadAllText((Join-Path $lab 'feed.json')),$utf8)
    Test-ClientStartup $true
    $expired = Invoke-UpdateFixture @('-ClientStatus') | ConvertFrom-Json
    Assert-Result ($expired.current -eq '1.0.1' -and $expired.previous -eq '1.0.0' -and
      $expired.latest -eq '1.0.1') 'expired catalog only authenticates installed client and built-in fallback'
    Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion','1.0.2') -Reject
    Set-TestFeed 2 @($next) -Tamper
    [IO.File]::WriteAllText($catalog,[IO.File]::ReadAllText((Join-Path $lab 'feed.json')),$utf8)
    Test-ClientStartup $false
  } finally { [IO.File]::WriteAllText($catalog,$pinned,$utf8) }
  $status = Invoke-UpdateFixture @('-ClientStatus') | ConvertFrom-Json
  Assert-Result ($status.localOnly -and $status.previous -eq '1.0.0') 'offline state after update'
  Assert-Result ((Get-FileHash -LiteralPath $key).Hash -eq $before) 'update did not touch encrypted credential'
  $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry -ConfigureConnection -TunnelClientPath (Join-Path $lab 'tunnel-client.exe') -TunnelId $fakeId -Force -ReadKeyFromStdin
  Assert-Result ($LASTEXITCODE -eq 0 -and (Get-FileHash -LiteralPath $client).Hash -eq $next.clientSha256) 'credential replacement preserves signed newer client'
  $rotated = (Get-FileHash -LiteralPath $key).Hash
  Assert-Result ($rotated -ne $before) 'test credential rotated'
  $committed = (Get-FileHash -LiteralPath $config).Hash
  Set-TestFeed 3 @($next,$bad)
  $null = Invoke-UpdateFixture @('-CheckClientUpdate')
  Invoke-UpdateFixture @('-UpdateClient','-ExpectedVersion','1.0.2') -Reject
  Assert-Result ((Get-FileHash -LiteralPath $config).Hash -eq $committed -and (Get-FileHash -LiteralPath $client).Hash -eq $next.clientSha256) 'automatic recovery'
  # A signed withdrawal is authoritative. A failed download or a forged
  # response above must not replace the cached authorization.
  Set-TestFeed 4 @($bad)
  Invoke-UpdateFixture @('-CheckClientUpdate') -Reject
  Test-ClientStartup $false
  Set-TestFeed 5 @($next,$bad)
  $null = Invoke-UpdateFixture @('-CheckClientUpdate')
  Test-ClientStartup $true
  $marker = Join-Path $state 'client-cache\previous.json'
  $lease = [IO.File]::Open($marker,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
  try { Invoke-UpdateFixture @('-RollbackClient','-ExpectedVersion','1.0.0') -Reject }
  finally { $lease.Dispose() }
  Assert-Result ((Get-FileHash -LiteralPath $config).Hash -eq $committed -and
    (Get-FileHash -LiteralPath $client).Hash -eq $next.clientSha256) 'failure to replace rollback marker restores previous pair'
  Test-ClientStartup $true
  Set-TestFeed 5 @($next,$bad) -Age -60
  [IO.File]::WriteAllText($catalog,[IO.File]::ReadAllText((Join-Path $lab 'feed.json')),$utf8)
  $null = Invoke-UpdateFixture @('-RollbackClient','-ExpectedVersion','1.0.0')
  Assert-Result ((Get-FileHash -LiteralPath $client).Hash -eq $base.clientSha256 -and (Get-FileHash -LiteralPath $key).Hash -eq $rotated) 'rollback preserves credential'
  # Only explicit replacement may repair an unsupported legacy configuration.
  [IO.File]::WriteAllText($config,'{"version":0}',$utf8)
  Test-ClientStartup $false
  $repair = @('-ConfigureConnection','-TunnelClientPath',(Join-Path $lab 'tunnel-client.exe'),'-TunnelId',$fakeId,'-ReadKeyFromStdin')
  $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry @repair 2>&1
  Assert-Result ($LASTEXITCODE -ne 0 -and (Get-FileHash -LiteralPath $key).Hash -eq $rotated) 'no implicit migration'
  $null = ('fixture-' + [Guid]::NewGuid().ToString('N')) | & pwsh -NoProfile -NonInteractive -File $entry @repair -Force
  Assert-Result ($LASTEXITCODE -eq 0 -and (Get-FileHash -LiteralPath $client).Hash -eq $base.clientSha256) 'explicit repair uses verified baseline'
  Test-ClientStartup $true
  Write-Host 'PASS lock, pinned EXE, signed compatibility, withdrawal, expiry, tampering, serial, update, key rotation, profile and marker failure, rollback and legacy repair'
} finally {
  $issuer.Dispose()
  $resolved = (Resolve-Path -LiteralPath $lab).Path
  if ([IO.Path]::GetDirectoryName($resolved) -ine $parent -or [IO.Path]::GetFileName($resolved) -cne $name -or
      (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw 'Unexpected fixture directory' }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}

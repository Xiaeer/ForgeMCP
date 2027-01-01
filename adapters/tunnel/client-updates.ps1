#Requires -Version 7.0
# Called only by the adapter, while holding its launcher lock. Do not read
# the credential envelope, change the profile or invoke a hosted operation.
Set-StrictMode -Version Latest

function Test-ClientVersion($Value) {
  return ($Value -is [string] -and $Value -cmatch '\A(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})\.(0|[1-9][0-9]{0,4})\z')
}

function Assert-CompatibleRelease([Collections.IDictionary]$Release, [hashtable]$Seen) {
  if (!(Test-ClientVersion $Release.version) -or
      $Release.archiveSha256 -isnot [string] -or $Release.archiveSha256 -notmatch '\A[a-f0-9]{64}\z' -or
      $Release.clientSha256 -isnot [string] -or $Release.clientSha256 -notmatch '\A[a-f0-9]{64}\z') {
    throw 'Malformed compatible release.'
  }
  if ($null -ne $Seen) {
    foreach ($value in $Release.version,$Release.clientSha256,$Release.archiveSha256) {
      if ($Seen.ContainsKey($value)) { throw 'Duplicate version or digest in compatibility catalog.' }
      $Seen[$value] = $true
    }
  }
}

function Read-ClientPolicy {
  $policy = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'client-compatibility.json')) | ConvertFrom-Json -AsHashtable
  if (!(Test-ClientVersion $policy.forgeVersion) -or
      $policy.endpoint -isnot [string] -or $policy.publicKey -isnot [string]) {
    throw 'Malformed compatibility policy.'
  }
  $seen = @{}
  Assert-CompatibleRelease $policy.baseline $seen
  if (!$policy.Contains('prior')) { $policy['prior'] = @() }
  if ($policy.prior -isnot [array] -or $policy.prior.Count -gt 16) { throw 'Invalid prior client list.' }
  foreach ($release in $policy.prior) {
    Assert-CompatibleRelease $release $seen
    if ([version]$release.version -ge [version]$policy.baseline.version) { throw 'Invalid prior client version.' }
  }
  if ([bool]$policy.endpoint -ne [bool]$policy.publicKey) { throw 'Incomplete compatibility publisher.' }
  return $policy
}

function Read-SignedClientCatalog([string]$Envelope, [Collections.IDictionary]$Policy, [switch]$AllowExpired) {
  if (!$Policy.publicKey -or $Envelope.Length -gt 65536) { throw 'Invalid compatibility feed.' }
  $document = $Envelope | ConvertFrom-Json -AsHashtable -Depth 5
  $content = [Convert]::FromBase64String($document.payload)
  $signature = [Convert]::FromBase64String($document.signature)
  $key = [Convert]::FromBase64String($Policy.publicKey)
  $rsa = [Security.Cryptography.RSA]::Create()
  try {
    $count = 0
    $rsa.ImportSubjectPublicKeyInfo($key, [ref]$count)
    if ($count -ne $key.Length -or $rsa.KeySize -lt 3072 -or
        !$rsa.VerifyData($content, $signature, [Security.Cryptography.HashAlgorithmName]::SHA256,
          [Security.Cryptography.RSASignaturePadding]::Pkcs1)) {
      throw 'Invalid compatibility signature.'
    }
  } finally { $rsa.Dispose() }
  $catalog = [Text.UTF8Encoding]::new($false,$true).GetString($content) | ConvertFrom-Json -AsHashtable -Depth 6
  if ($catalog.format -isnot [long] -or $catalog.format -ne 1 -or
      $catalog.forgeVersion -isnot [string] -or $catalog.forgeVersion -cne $Policy.forgeVersion -or
      $catalog.serial -isnot [long] -or $catalog.serial -lt 1 -or
      $catalog.expiresUnix -isnot [long] -or (!$AllowExpired -and $catalog.expiresUnix -le [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()) -or
      $catalog.releases -isnot [array] -or $catalog.releases.Count -gt 64) {
    throw 'Expired or incompatible client catalog.'
  }
  $seen = @{}
  foreach ($release in @($Policy.baseline) + $Policy.prior) { Assert-CompatibleRelease $release $seen }
  foreach ($release in $catalog.releases) {
    Assert-CompatibleRelease $release $seen
    if ([version]$release.version -le [version]$Policy.baseline.version) {
      throw 'The signed catalog may only add versions newer than the built-in baseline.'
    }
  }
  return $catalog
}

function Receive-ClientBytes([uri]$Uri, [int]$Limit) {
  if (!$Uri.IsAbsoluteUri -or $Uri.Scheme -ne 'https' -or $Uri.UserInfo -or $Uri.Fragment) {
    throw 'A public HTTPS download address is required.'
  }
  $http = [Net.Http.HttpClient]::new()
  try {
    $http.MaxResponseContentBufferSize = $Limit
    $http.Timeout = [TimeSpan]::FromSeconds(75)
    $reply = $http.GetAsync($Uri).GetAwaiter().GetResult()
    try {
      [void]$reply.EnsureSuccessStatusCode()
      if ($reply.RequestMessage.RequestUri.Scheme -ne 'https') { throw 'Insecure download redirect.' }
      return ,$reply.Content.ReadAsByteArrayAsync().GetAwaiter().GetResult()
    } finally { $reply.Dispose() }
  } finally { $http.Dispose() }
}

function Get-ClientReleases([Collections.IDictionary]$Policy, [string]$Cache, [switch]$Refresh, [string]$InstalledHash) {
  if ($Refresh -and $InstalledHash) { throw 'Installed client verification must be offline.' }
  $builtIn = @($Policy.baseline) + $Policy.prior
  if (!$Policy.endpoint) { return ,$builtIn }
  $file = Join-Path $Cache ('catalog-' + $Policy.forgeVersion + '.json')
  $cached = $null
  if (Test-Path -LiteralPath $file -PathType Leaf) {
    [void](Assert-PrivateFileAcl $file 'Compatibility catalog')
    if ((Get-Item -LiteralPath $file).Length -gt 65536) { throw 'Oversized compatibility catalog.' }
    $previous = [IO.File]::ReadAllText($file)
    # Expiry prevents new upgrades, but an unavailable publisher must not
    # strand an already installed client with a verifiable signature.
    $cached = Read-SignedClientCatalog $previous $Policy -AllowExpired:($Refresh -or $InstalledHash)
    if ($InstalledHash -and $cached.expiresUnix -le [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()) {
      # An expired signature may identify the running version, never a new
      # candidate. The built-in list still authorizes a local rollback.
      $cached.releases = @($cached.releases | Where-Object clientSha256 -EQ $InstalledHash)
    }
  }
  if ($Refresh) {
    $envelope = [Text.UTF8Encoding]::new($false,$true).GetString((Receive-ClientBytes $Policy.endpoint 65536))
    $catalog = Read-SignedClientCatalog $envelope $Policy
    if ($null -ne $cached -and ($catalog.serial -lt $cached.serial -or
        ($catalog.serial -eq $cached.serial -and ($previous | ConvertFrom-Json).payload -cne ($envelope | ConvertFrom-Json).payload))) {
      throw 'Compatibility catalog rollback or conflicting serial.'
    }
    if ($null -ne $cached) {
      foreach ($release in $catalog.releases) {
        $known = $cached.releases | Where-Object version -CEQ $release.version | Select-Object -First 1
        if ($known -and ($known.clientSha256 -ine $release.clientSha256 -or $known.archiveSha256 -ine $release.archiveSha256)) {
          throw 'A known release changed its digest. Publish a distinct version.'
        }
      }
    }
    [void](Write-PrivateTextFile $file $envelope)
    $cached = $catalog
  }
  if ($null -eq $cached) { return ,$builtIn }
  return ,@(($builtIn + $cached.releases) | Sort-Object { [version]$_.version } -Descending)
}

function Open-ApprovedClient([Collections.IDictionary]$Configuration, [Collections.IDictionary]$Connection) {
  # Older launchers recorded hashes for arbitrary EXEs and scripts. A local
  # config hash alone cannot authorize sending an account key to that file.
  $policy = Read-ClientPolicy
  $path = $Connection.tunnelClient
  if ([IO.Path]::GetExtension($path) -ine '.exe') { throw 'Unsupported managed client type.' }
  $stream = [IO.File]::Open($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
  try {
    $hash = (Get-FileHash -Algorithm SHA256 -InputStream $stream).Hash
    if ($hash -ine $Configuration.connection.tunnelClientSha256) { throw 'Managed client changed.' }
    $releases = @($policy.baseline) + $policy.prior
    if ($hash -notin $releases.clientSha256 -and $policy.endpoint) {
      $cache = Assert-PrivateDirectoryAcl (Join-Path $Connection.configDirectory 'client-cache') 'Compatibility cache'
      $releases = Get-ClientReleases $policy $cache -InstalledHash $hash
    }
    if ($hash -notin $releases.clientSha256) { throw 'Client outside compatibility list.' }
    return $stream
  } catch {
    $stream.Dispose()
    throw
  }
}

function Save-ClientCache([string]$Cache, [Collections.IDictionary]$Release, [string]$Source) {
  Assert-CompatibleRelease $Release
  $hash = $Release.clientSha256.ToLowerInvariant()
  $destination = Join-Path $Cache "$hash.exe"
  if (!(Test-Path -LiteralPath $destination)) {
    $temp = Join-Path $Cache ([Guid]::NewGuid().ToString('N') + '.partial')
    try {
      if ($Source) {
        [IO.File]::Copy($Source,$temp)
      } else {
        $version = $Release.version
        $url = "https://github.com/openai/tunnel-client/releases/download/v$version/tunnel-client-v$version-windows-amd64.zip"
        $bytes = Receive-ClientBytes $url 64MB
        $stream = [IO.MemoryStream]::new($bytes,$false)
        try {
          if ((Get-FileHash -InputStream $stream).Hash -ine $Release.archiveSha256) { throw 'Incorrect ZIP digest.' }
          $stream.Position = 0
          $zip = [IO.Compression.ZipArchive]::new($stream,[IO.Compression.ZipArchiveMode]::Read)
          try {
            $entry = @($zip.Entries | Where-Object FullName -CEQ 'tunnel-client.exe')
            if ($entry.Count -ne 1 -or $entry[0].Length -lt 1 -or $entry[0].Length -gt 128MB) { throw 'Unexpected ZIP layout.' }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry[0],$temp,$false)
          } finally { $zip.Dispose() }
        } finally { $stream.Dispose() }
      }
      Set-PrivateFileAcl $temp
      if ((Get-FileHash -LiteralPath $temp).Hash -ine $hash) { throw 'Incorrect client digest.' }
      [IO.File]::Move($temp,$destination)
    } finally {
      if (Test-Path -LiteralPath $temp -PathType Leaf) { Remove-Item -LiteralPath $temp -Force }
    }
  }
  [void](Assert-PrivateFileAcl $destination 'Cached client')
  if ((Get-FileHash -LiteralPath $destination).Hash -ine $hash) { throw 'Cached client failed verification.' }
  return $destination
}

function Invoke-ClientMaintenance([string]$Action, [Collections.IDictionary]$Configuration,
                                  [Collections.IDictionary]$Connection, [string]$ExpectedVersion) {
  $policy = Read-ClientPolicy
  $cache = New-PrivateDirectory (Join-Path $Connection.configDirectory 'client-cache')
  $currentHash = $Configuration.connection.tunnelClientSha256
  $offlineHash = if ($Action -in @('ClientStatus','ConnectionSettings','RollbackClient')) { $currentHash } else { '' }
  $releases = Get-ClientReleases $policy $cache -Refresh:($Action -eq 'CheckClientUpdate') -InstalledHash $offlineHash
  $current = $releases | Where-Object clientSha256 -EQ $currentHash | Select-Object -First 1
  if (!$current) { throw 'Installed client is outside the compatibility list. Reconfigure with a supported package.' }
  if ($Action -eq 'ConnectionSettings') {
    # Only the editable fields and an optimistic concurrency check. No local
    # paths, profile contents or credentials cross the adapter boundary.
    return ([ordered]@{ current=$current.version; tunnelId=$Connection.tunnelId
      proxyMode=$Connection.proxyMode; proxyUrl=$Connection.proxyUrl
      configHash=(Get-FileHash -LiteralPath $Connection.configPath).Hash } | ConvertTo-Json -Compress)
  }
  $latest = $releases[0]
  $marker = Join-Path $cache 'previous.json'
  $previous = $null
  if (Test-Path -LiteralPath $marker -PathType Leaf) {
    [void](Assert-PrivateFileAcl $marker 'Client rollback marker')
    if ((Get-Item -LiteralPath $marker).Length -gt 1024) { throw 'Invalid rollback marker.' }
    $pair = [IO.File]::ReadAllText($marker) | ConvertFrom-Json -AsHashtable
    if ($pair.current -ieq $currentHash) {
      $previous = $releases | Where-Object clientSha256 -EQ $pair.previous | Select-Object -First 1
    }
  }
  if ($Action -in @('CheckClientUpdate','ClientStatus')) {
    $restore = if ($previous) { $previous.version } else { '' }
    return ([ordered]@{ current=$current.version; latest=$latest.version; previous=$restore
      online=[bool]$policy.endpoint; localOnly=($Action -eq 'ClientStatus') } | ConvertTo-Json -Compress)
  }
  $rollback = $Action -eq 'RollbackClient'
  $target = if ($rollback) { $previous } else { $latest }
  if (!$target -or $target.version -cne $ExpectedVersion -or $target.clientSha256 -ieq $currentHash) {
    throw 'No matching compatible client. Check again.'
  }
  [void](Save-ClientCache $cache $current $Connection.tunnelClient)
  if ($rollback -and !(Test-Path -LiteralPath (Join-Path $cache "$($target.clientSha256).exe") -PathType Leaf)) {
    throw 'Previous client is not available locally.'
  }
  $candidate = Save-ClientCache $cache $target ''
  # No hosted doctor, API key or tunnel. Verify the staged copy against the
  # existing profile while the old configuration is still authoritative.
  $original = [IO.File]::ReadAllText($Connection.configPath)
  $configChanged = $false
  $change = Install-ManagedTunnelClient $candidate $Connection.configDirectory $target.clientSha256
  try {
    if ($change.Sha256 -ine $target.clientSha256) { throw 'Staged client changed during update.' }
    $saved = Save-ManagedEnvironment
    try { $profiles = Get-ExistingTunnelProfiles $change.Path $Connection.profileDirectory }
    finally { Restore-ManagedEnvironment $saved }
    if ($profiles.Count -ne 1 -or !$profiles.Contains($Connection.gatewayProfile)) { throw 'Incompatible tunnel profile.' }
    $Configuration.connection.tunnelClientSha256 = $change.Sha256
    $Configuration.connection.tunnelClientPath = $change.Path
    [void](Write-LauncherConfig $Connection.configPath $Configuration)
    $configChanged = $true
    $from = if ($rollback) { '' } else { $currentHash }
    [void](Write-PrivateTextFile $marker (@{current=$change.Sha256;previous=$from} | ConvertTo-Json -Compress))
  } catch {
    $errorRecord = $_
    # Keep both binaries if the configuration itself cannot be restored.
    # On the next invocation, repair selects the one its digest authorizes.
    if ($configChanged) { [void](Write-PrivateTextFile $Connection.configPath $original) }
    Undo-ManagedTunnelClient $change
    throw $errorRecord
  }
  Complete-ManagedTunnelClient $change
  return $target.version
}

#Requires -Version 7.0
# Simulated Gemini and another private MCP client. All requests use IPv4
# loopback, including consent and token exchange. Never follow the callback.
[CmdletBinding()]
param([switch]$WithMxc)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $IsWindows -or $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
  throw 'Use a normal non-elevated Windows account.'
}
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..\target\release')).Path
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
$name = 'ForgeMCP-remote-' + [Guid]::NewGuid().ToString('N')
$lab = Join-Path $temp $name
$bin = Join-Path $lab 'runtime'
$core = Join-Path $bin 'forgemcp.exe'
$data = Join-Path $lab 'registry'
$project = Join-Path $lab '临时项目 A'
$other = Join-Path $lab '临时项目 B'
$origin = 'https://connect.example.test'
$callback = 'https://oauth-redirect.googleusercontent.com/r/fixture'
$httpHandler = [Net.Http.HttpClientHandler]::new()
$httpHandler.AllowAutoRedirect = $false
$httpHandler.UseCookies = $false
$httpHandler.UseProxy = $false
$http = [Net.Http.HttpClient]::new($httpHandler)
$http.Timeout = [TimeSpan]::FromSeconds(70)
$processes = [Collections.Generic.List[Diagnostics.Process]]::new()
$script:Counter = 0

function Assert-Remote([bool]$Condition,[string]$Label) {
  if (-not $Condition) { throw "Failed remote check $Label" }
}

function Invoke-LocalConfig([string[]]$Arguments) {
  $null = & $core --data-root $data project @Arguments
  if ($LASTEXITCODE) { throw "Project command failed $($Arguments[0])" }
}

function Start-RemoteFixture([string]$Profile,[string]$Mode,[switch]$PanelEvents,[byte[]]$LinkKey,$Resume,[switch]$GeminiLog) {
  $psi = [Diagnostics.ProcessStartInfo]::new()
  $psi.FileName = Join-Path $bin 'forgemcp-remote.exe'
  foreach ($arg in @('--port','0','--client',$Profile,'--max-access',$Mode,'--core',$core,'--data-root',$data,
      '--origin',$origin)) { $psi.ArgumentList.Add($arg) }
  if ($PanelEvents -or $LinkKey -or $GeminiLog) { $psi.ArgumentList.Add('--panel-events') }
  if ($GeminiLog) { $psi.ArgumentList.Add('--gemini-log') }
  if ($LinkKey) {
    $psi.ArgumentList.Add('--gemini-state')
    $psi.ArgumentList.Add((Join-Path $lab 'gemini.link'))
  }
  if ($Profile -ne 'gemini') {
    $psi.ArgumentList.Add('--redirect-uri')
    $psi.ArgumentList.Add($callback)
  }
  $psi.WorkingDirectory = $bin
  $psi.UseShellExecute = $false
  $psi.CreateNoWindow = $true
  $psi.RedirectStandardInput = $true
  $psi.RedirectStandardOutput = $true
  $psi.RedirectStandardError = $true
  $psi.Environment['FORGEMCP_REMOTE_SENTINEL'] = 'never-inherit'
  $p = [Diagnostics.Process]::Start($psi)
  $processes.Add($p)
  # Windows PowerShell and .NET Framework may open the input stream with a BOM.
  $p.StandardInput.BaseStream.Write([byte[]]@(239,187,191),0,3)
  if ($LinkKey) {
    $p.StandardInput.BaseStream.WriteByte(75)
    $p.StandardInput.BaseStream.Write($LinkKey,0,$LinkKey.Length)
  }
  $p.StandardInput.BaseStream.Flush()
  $line = $p.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(15)).GetAwaiter().GetResult()
  Assert-Remote (![string]::IsNullOrEmpty($line)) 'local control frame'
  $control = $line | ConvertFrom-Json -AsHashtable
  $control.testProfile = $Profile
  Assert-Remote ($control.endpoint -ceq "$origin/mcp" -and $control.port -gt 0) 'public metadata and private listener'
  if ($Profile -eq 'gemini') {
    Assert-Remote ($control.dynamic -and !$control.clientId -and !$control.clientSecret) 'automatic client registration'
    $metadata = (Invoke-Loopback $control '/.well-known/oauth-authorization-server').json
    Assert-Remote ($metadata.registration_endpoint -ceq "$origin/register") 'registration discovery'
    if ($Resume) {
      $control.clientId = $Resume.clientId
      $control.clientSecret = $Resume.clientSecret
      return $control
    }
    $registration = Invoke-Loopback $control '/register' 'POST' @{
      redirect_uris=@($callback,'https://oauth-redirect.googleusercontent.com/a/fixture')
      grant_types=@('authorization_code','refresh_token')
      response_types=@('code')
      token_endpoint_auth_method='client_secret_post'
      client_name='local'
    } @{} 201
    $control.clientId = $registration.json.client_id
    $control.clientSecret = $registration.json.client_secret
  }
  return $control
}

function Invoke-Loopback($Control,[string]$Path,[string]$Method='GET',$Content=$null,[hashtable]$Headers=@{},[int]$Expected=200) {
  $target = "http://127.0.0.1:$([int]$Control.port)$Path"
  $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::new($Method),$target)
  try {
    if ($null -ne $Content) {
      if ($Content -is [string]) {
        $request.Content = [Net.Http.StringContent]::new($Content,[Text.Encoding]::UTF8,'application/x-www-form-urlencoded')
      } else {
        $json = ConvertTo-Json -InputObject $Content -Depth 30 -Compress
        $request.Content = [Net.Http.StringContent]::new($json,[Text.Encoding]::UTF8,'application/json')
      }
    }
    foreach ($key in $Headers.Keys) { $request.Headers.Add([string]$key,[string]$Headers[$key]) }
    $response = $http.SendAsync($request).GetAwaiter().GetResult()
    try {
      $status = [int]$response.StatusCode
      if ($status -ne $Expected) { throw "Expected $Expected, received $status on $Method $($Path.Split('?')[0])" }
      $text = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
      Assert-Remote (!$text.Contains($Control.pairing) -and (!$Control.clientSecret -or !$text.Contains($Control.clientSecret))) 'control secrets stay local'
      $out = @{ text=$text; location=$response.Headers.Location }
      if ($response.Headers.Contains('Set-Cookie')) {
        $out.cookie = @($response.Headers.GetValues('Set-Cookie'))[0].Split(';')[0]
      }
      if ($response.Headers.Contains('Referrer-Policy')) {
        $out.referrerPolicy = $response.Headers.GetValues('Referrer-Policy') -join ','
      }
      if ($response.Headers.Contains('Mcp-Session-Id')) {
        $out.session = @($response.Headers.GetValues('Mcp-Session-Id'))[0]
      }
      if ($text.StartsWith('{')) { $out.json = $text | ConvertFrom-Json -Depth 90 -AsHashtable }
      if ($Path -ceq '/token' -and $status -eq 200 -and $Control.testProfile -ceq 'gemini') {
        $mime = $response.Content.Headers.ContentType
        Assert-Remote ($mime.MediaType -ceq 'application/json' -and $mime.CharSet -ieq 'UTF-8' -and
          $out.json.token_type -ceq 'bearer' -and $out.json.expires_in -gt 0 -and $out.json.expires_in -le 900) 'Google token response'
      }
      return $out
    } finally { $response.Dispose() }
  } finally { $request.Dispose() }
}

function Get-ConsentNonce($Page) {
  Assert-Remote ($Page.text -cmatch 'name="nonce" value="([a-f0-9]+)"') 'consent page'
  return $Matches[1]
}

function New-LocalGrant($Control,[switch]$Remember,[string]$Cookie) {
  $verifier = ([Guid]::NewGuid().ToString('N') + [Guid]::NewGuid().ToString('N'))
  $hash = [Security.Cryptography.SHA256]::HashData([Text.Encoding]::ASCII.GetBytes($verifier))
  $challenge = [Convert]::ToBase64String($hash).Replace('+','-').Replace('/','_').TrimEnd('=')
  $url = "/authorize?response_type=code&client_id=$($Control.clientId)&redirect_uri=$callback&state=test-state&resource=$origin/mcp&scope=mcp&code_challenge=$challenge&code_challenge_method=S256"
  $browser = @{}
  if ($Cookie) { $browser.Cookie = $Cookie }
  $page = Invoke-Loopback $Control $url -Headers $browser
  Assert-Remote ($page.text.Contains('name="pairing"') -eq (!$Cookie)) 'only the paired browser skips code entry'
  Assert-Remote ($page.referrerPolicy -ceq 'strict-origin') 'consent preserves origin without the OAuth query'
  $form = "nonce=$(Get-ConsentNonce $page)&decision=allow"
  if (!$Cookie) { $form += "&pairing=$($Control.pairing)" }
  if ($Remember) { $form += '&remember=yes' }
  $browser.Origin = $origin
  $browser.Referer = "$origin/"
  $redirect = Invoke-Loopback $Control '/authorize' 'POST' $form $browser 303
  Assert-Remote ($redirect.referrerPolicy -ceq 'no-referrer') 'callback omits referrer'
  Assert-Remote ($redirect.location.AbsoluteUri -cmatch "^$([regex]::Escape($callback))\?state=test-state&code=([a-f0-9]+)$") 'pinned callback and state'
  $auth = "client_id=$($Control.clientId)&client_secret=$($Control.clientSecret)"
  $body = "$auth&grant_type=authorization_code&code=$($Matches[1])&redirect_uri=$callback&resource=$origin/mcp&code_verifier=$verifier"
  $result = Invoke-Loopback $Control '/token' 'POST' $body
  $type = if ($Control.testProfile -ceq 'gemini') { 'bearer' } else { 'Bearer' }
  Assert-Remote ($result.json.token_type -ceq $type -and $result.json.access_token) 'approved connection'
  if ($Remember) { $result.json.cookie = $redirect.cookie }
  elseif (!$Cookie) { Assert-Remote (!$redirect.ContainsKey('cookie')) 'temporary pairing does not remember the browser' }
  return $result.json
}

function New-RemoteSession($Control,$Grant,[string]$Version='2025-11-25') {
  $headers = @{ Authorization="Bearer $($Grant.access_token)"; Accept='application/json, text/event-stream' }
  $init = @{jsonrpc='2.0';id='open';method='initialize';params=@{protocolVersion=$Version;capabilities=@{};
    clientInfo=@{name='local';version='1.0'}}}
  $opened = Invoke-Loopback $Control '/mcp' 'POST' $init $headers
  Assert-Remote ($opened.json.result.protocolVersion -eq $Version -and $opened.session) 'negotiated protocol and session'
  $headers['Mcp-Session-Id'] = $opened.session
  $headers['MCP-Protocol-Version'] = $Version
  $null = Invoke-Loopback $Control '/mcp' 'POST' @{jsonrpc='2.0';method='notifications/initialized'} $headers 202
  return @{ control=$Control; headers=$headers }
}

function Invoke-RemoteRpc($Connection,[string]$Method,[hashtable]$Parameters) {
  $script:Counter++
  $rpc = @{jsonrpc='2.0';id=$script:Counter;method=$Method;params=$Parameters}
  $reply = Invoke-Loopback $Connection.control '/mcp' 'POST' $rpc $Connection.headers
  Assert-Remote ($reply.json.id -eq $script:Counter -and !$reply.json.Contains('error')) "RPC $Method"
  return $reply.json.result
}

function Test-ConcurrentRequests($Connection) {
  $requests = @()
  $jobs = @()
  try {
    $target = "http://127.0.0.1:$([int]$Connection.control.port)/mcp"
    foreach ($number in 1..9) {
      $message = @{jsonrpc='2.0';id="parallel-$number";method='ping'}
      if ($number % 3 -eq 1) { $message.method = 'tools/list' }
      if ($number % 3 -eq 2) {
        $message.method = 'tools/call'
        $message.params = @{name='list_projects';arguments=@{}}
      }
      $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Post,$target)
      $requests += $request
      $request.Content = [Net.Http.StringContent]::new(($message | ConvertTo-Json -Compress -Depth 8),[Text.Encoding]::UTF8,'application/json')
      foreach ($key in $Connection.headers.Keys) { $request.Headers.Add($key,$Connection.headers[$key]) }
      $jobs += $http.SendAsync($request)
    }
    # Read in reverse order to verify that requests do not trade responses.
    foreach ($number in 9..1) {
      $response = $jobs[$number-1].GetAwaiter().GetResult()
      try {
        Assert-Remote ($response.IsSuccessStatusCode) 'concurrent HTTP request'
        $body = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json -AsHashtable
        Assert-Remote ($body.id -ceq "parallel-$number" -and $body.Contains('result')) 'JSON-RPC correlation'
        switch ($number % 3) {
          1 { Assert-Remote ($body.result.tools.Count -gt 0) 'concurrent tool catalog' }
          2 { Assert-Remote ($body.result.structuredContent.projects.Count -eq 0) 'concurrent project list' }
          0 { Assert-Remote ($body.result.Count -eq 0) 'concurrent ping' }
        }
      } finally { $response.Dispose() }
    }
  } finally {
    foreach ($request in $requests) { $request.Dispose() }
  }
  $null = Invoke-Loopback $Connection.control '/mcp' 'POST' @{
    jsonrpc='2.0';method='notifications/cancelled';params=@{requestId='parallel-1'}
  } $Connection.headers 202
  Write-Host 'PASS concurrent request correlation and late cancellation notification'
}

function Update-GeminiAccess($Control,$Grant) {
  $auth = "client_id=$($Control.clientId)&client_secret=$($Control.clientSecret)"
  $refresh = "$auth&grant_type=refresh_token&refresh_token=$($Grant.refresh_token)"
  $tokens = (Invoke-Loopback $Control '/token' 'POST' $refresh).json
  Assert-Remote ($tokens.refresh_token -ceq $Grant.refresh_token -and
    $tokens.access_token -cne $Grant.access_token) 'silent authenticated refresh'
  return $tokens
}

function Test-GeminiReconnect {
  $key = [Security.Cryptography.RandomNumberGenerator]::GetBytes(32)
  Invoke-LocalConfig @('access','alpha','gemini','read-only')
  # Register just once. A returning Gemini app reuses the original registration.
  $previous = $null
  foreach ($round in 1,2) {
    $current = Start-RemoteFixture 'gemini' 'read-only' -LinkKey $key -Resume $previous
    $temporary = New-LocalGrant $current
    if ($round -eq 2) {
      Assert-Remote ($current.link -ceq 'registered' -and $current.pairing -cne $previous.pairing) 'registration only after restart'
    }
    # Adding an app can discover tools and end its session before the first chat.
    $setup = New-RemoteSession $current $temporary
    $catalog = Invoke-RemoteRpc $setup 'tools/list' @{}
    Assert-Remote ($catalog.tools.Count -eq 9 -and $catalog.tools.name -ccontains 'list_projects' -and
      !$catalog['nextCursor']) 'complete read-only tool list during setup'
    $null = Invoke-Loopback $current '/mcp' 'DELETE' $null $setup.headers 204
    $connection = New-RemoteSession $current $temporary
    $list = Invoke-RemoteTool $connection 'list_projects'
    Assert-Remote ($list.projects.Count -eq 1 -and $list.projects[0].project -ceq 'alpha') 'paired app sees its project'
    $process = $processes[-1]
    $process.StandardInput.Close()
    Assert-Remote ($process.WaitForExit(9000) -and !$process.ExitCode) 'temporary connection stopped'
    Assert-Remote (($process.StandardOutput.ReadToEnd().Trim() -replace '\r','') -ceq
      (@('gemini-authorized','mcp-received','session-opened','session-ready','tools-listed','projects-listed') -join [char]10) -and
      !$process.StandardError.ReadToEnd()) 'temporary connection progress'
    $previous = $current
  }
  Write-Host 'PASS Gemini re-paired with a new code and the same app after restart, without the 30-day option'
  Invoke-LocalConfig @('access','alpha','gemini','off')
  $first = Start-RemoteFixture 'gemini' 'read-only' -LinkKey $key -Resume $previous
  Assert-Remote ($first.link -ceq 'registered') 'same application after a second restart'
  $grant = New-LocalGrant $first -Remember
  # A refresh can finish before the first MCP request arrives.
  $fresh = Update-GeminiAccess $first $grant
  $setup = New-RemoteSession $first $grant
  Assert-Remote ((Invoke-RemoteRpc $setup 'tools/list' @{}).tools.Count -eq 9) 'initial discovery after refresh'
  $setup.headers.Authorization = "Bearer $($fresh.access_token)"
  Assert-Remote ((Invoke-RemoteTool $setup 'list_projects').projects.Count -eq 0) 'renewal uses the same session'
  $process = $processes[-1]
  $process.StandardInput.Close()
  Assert-Remote ($process.WaitForExit(9000) -and !$process.ExitCode) 'saved adapter stopped'
  Assert-Remote (($process.StandardOutput.ReadToEnd().Trim() -replace '\r','') -ceq
    (@('gemini-remembered','gemini-refreshed','mcp-received','session-opened','session-ready','tools-listed',
      'projects-listed') -join [char]10) -and !$process.StandardError.ReadToEnd()) 'saved connection progress'
  $next = Start-RemoteFixture 'gemini' 'read-only' -LinkKey $key -Resume $first -GeminiLog
  $diagnostics = $processes[-1].StandardError.ReadToEndAsync()
  Assert-Remote ($next.link -ceq 'remembered' -and $next.pairing -cne $first.pairing) 'restart with new pairing code'
  $auth = "client_id=$($next.clientId)&client_secret=$($next.clientSecret)"
  $tokens = Update-GeminiAccess $next $fresh
  $session = New-RemoteSession $next $grant
  $session.headers.Authorization = "Bearer $($tokens.access_token)"
  Assert-Remote ((Invoke-RemoteTool $session 'list_projects').projects.Count -eq 0) 'project access is still off'
  Invoke-LocalConfig @('access','alpha','gemini','read-only')
  Assert-Remote ((Invoke-RemoteTool $session 'list_projects').projects.Count -eq 1) 'current project permissions'
  $renewed = New-LocalGrant $next -Cookie $grant.cookie
  $updated = Update-GeminiAccess $next $renewed
  $setup = New-RemoteSession $next $renewed
  $latest = Update-GeminiAccess $next $updated
  Assert-Remote ((Invoke-RemoteRpc $setup 'tools/list' @{}).tools.Count -eq 9) 'discovery during refresh after confirmation'
  $null = Invoke-Loopback $next '/mcp' 'DELETE' $null $setup.headers 204
  $chat = New-RemoteSession $next $latest
  $list = Invoke-RemoteTool $chat 'list_projects'
  Assert-Remote ($list.projects.Count -eq 1 -and $list.projects[0].project -ceq 'alpha') 'first chat after confirmation'
  $null = Invoke-Loopback $next '/revoke' 'POST' "$auth&token=$($renewed.refresh_token)"
  $process = $processes[-1]
  $process.StandardInput.Close()
  Assert-Remote ($process.WaitForExit(9000) -and !$process.ExitCode) 'revoked adapter stopped'
  Assert-Remote (($process.StandardOutput.ReadToEnd().Trim() -replace '\r','') -ceq
    (@('gemini-refreshed','mcp-received','session-opened','session-ready','projects-listed',
      'gemini-remembered','gemini-refreshed','mcp-received','session-opened','session-ready','tools-listed',
      'projects-listed','gemini-revoked') -join [char]10)) 'latest approval progress only'
  # The separate diagnostic stream must retain repeated requests that the
  # progress indicator intentionally coalesces. Never echo the raw stream.
  $events = $diagnostics.GetAwaiter().GetResult().Trim() -split '\r?\n'
  $index = 0
  $actual = foreach ($line in $events) {
    $index++
    Assert-Remote ($line -cmatch "^G1 $index [0-9]{13} [0-9]+ ((GET|POST|DELETE) [a-z-]+ [0-9]{3} [a-z-]+ [a-z-]+) 0$") 'fixed diagnostic fields'
    $Matches[1]
  }
  $expected = @(
    'GET issuer 200 - -','POST token 200 refresh renewed','POST mcp 200 initialize mcp-current',
    'POST mcp 202 initialized -','POST mcp 200 projects -','POST mcp 200 projects -',
    'GET authorize 200 authorize confirm-page','POST authorize 303 consent confirmed',
    'POST token 200 code saved-refresh','POST token 200 refresh renewed',
    'POST mcp 200 initialize mcp-current','POST mcp 202 initialized -','POST token 200 refresh renewed',
    'POST mcp 200 tools-list -','DELETE mcp 204 close -','POST mcp 200 initialize mcp-current',
    'POST mcp 202 initialized -','POST mcp 200 projects -','POST revoke 200 revoke revoked'
  )
  Assert-Remote (($actual -join [char]10) -ceq ($expected -join [char]10)) 'one sanitized record for each local request'
  Write-Host 'PASS Gemini diagnostics captured all 19 requests, including repeated refresh and browser reconnection'
  $last = Start-RemoteFixture 'gemini' 'read-only' -LinkKey $key -Resume $first
  Assert-Remote ($last.link -ceq 'registered') 'revoked registration may re-pair'
  $null = New-LocalGrant $last
  $process = $processes[-1]
  $process.StandardInput.Close()
  Assert-Remote ($process.WaitForExit(9000) -and !$process.ExitCode -and
    $process.StandardOutput.ReadToEnd().Trim() -ceq 'gemini-authorized' -and
    !$process.StandardError.ReadToEnd()) 'restart and re-pair without new registration'
  Write-Host 'PASS remembered Gemini pairing, immediate refresh, restart, browser confirmation, tools and first chat, durable revocation'
}

function Invoke-RemoteTool($Connection,[string]$Tool,[hashtable]$Parameters=@{}) {
  $result = Invoke-RemoteRpc $Connection 'tools/call' @{name=$Tool;arguments=$Parameters}
  Assert-Remote (!$result['isError']) "accepted $Tool"
  if ($Connection.control.testProfile -ceq 'gemini') {
    # Consume only the text Gemini sees. Check structuredContent for parity,
    # but never use it as a fallback if the text is missing or a placeholder.
    $blocks = @($result.content | Where-Object { $_.type -ceq 'text' })
    Assert-Remote ($blocks.Count -eq 1 -and $blocks[0].text.StartsWith('{')) "Gemini JSON text for $Tool"
    $decoded = ConvertFrom-Json -InputObject $blocks[0].text -AsHashtable -Depth 90
    Assert-Remote ((ConvertTo-Json -InputObject $decoded -Compress -Depth 90) -ceq
      (ConvertTo-Json -InputObject $result.structuredContent -Compress -Depth 90)) "matching outputs for $Tool"
    return $decoded
  }
  if ($Tool -ceq 'list_projects') {
    Assert-Remote (!$result.content[0].text.StartsWith('{')) 'other profiles retain the original Core result'
  }
  return $result.structuredContent
}

try {
  foreach ($dir in @($bin,$project,$other)) { [void][IO.Directory]::CreateDirectory($dir) }
  foreach ($file in @('forgemcp.exe','forgemcp-native-sandbox.exe','forgemcp-remote.exe')) {
    Copy-Item -LiteralPath (Join-Path $source $file) -Destination (Join-Path $bin $file)
  }
  [IO.File]::WriteAllText((Join-Path $project 'marker.txt'),'private-a')
  $sample = "中文 `"quoted`"\path`r`nsecond line"
  [IO.File]::WriteAllText((Join-Path $project 'sample.txt'),$sample)
  $pixel = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='
  [IO.File]::WriteAllBytes((Join-Path $project 'pixel.png'),[Convert]::FromBase64String($pixel))
  [IO.File]::WriteAllText((Join-Path $other 'marker.txt'),'private-b')
  Invoke-LocalConfig @('add',$project,'--alias','alpha')
  Invoke-LocalConfig @('add',$other,'--alias','alpha-dev')
  $google = Start-RemoteFixture 'gemini' 'sandboxed-exec' -PanelEvents
  $panel = $processes[0].StandardOutput
  $authorized = $panel.ReadLineAsync()
  $second = Start-RemoteFixture 'private-ai' 'read-only'
  $metadata = Invoke-Loopback $google '/.well-known/oauth-protected-resource/mcp'
  Assert-Remote ($metadata.json.resource -ceq "$origin/mcp") 'discovery'
  Assert-Remote (!$authorized.IsCompleted) 'registration is separate from authorization'
  $grant = New-LocalGrant $google
  Assert-Remote ($authorized.Wait(3000) -and $authorized.Result -ceq 'gemini-authorized') 'panel receives confirmation after approval'
  $received = $panel.ReadLineAsync()
  Assert-Remote (!$received.IsCompleted) 'OAuth alone does not indicate an MCP request'
  $connection = New-RemoteSession $google $grant
  Assert-Remote ($received.Wait(3000) -and $received.Result -ceq 'mcp-received') 'first authenticated MCP request'
  $opened = $panel.ReadLineAsync()
  Assert-Remote ($opened.Wait(3000) -and $opened.Result -ceq 'session-opened') 'panel receives only the session marker'
  $ready = $panel.ReadLineAsync()
  Assert-Remote ($ready.Wait(3000) -and $ready.Result -ceq 'session-ready') 'client confirmed the MCP session'
  $tools = $panel.ReadLineAsync()
  $bGrant = New-LocalGrant $second
  $b = New-RemoteSession $second $bGrant '2025-06-18'
  Assert-Remote (!$tools.IsCompleted) 'initialization alone does not discover tools'
  $null = Invoke-RemoteRpc $connection 'tools/list' @{}
  Assert-Remote ($tools.Wait(3000) -and $tools.Result -ceq 'tools-listed') 'client requested the tool list'
  $listed = $panel.ReadLineAsync()
  Assert-Remote (!$listed.IsCompleted) 'tool discovery is separate from listing projects'
  Test-ConcurrentRequests $connection
  Assert-Remote ($listed.Wait(3000) -and $listed.Result -ceq 'projects-listed') 'authenticated project list reached Core'
  Write-Host 'PASS panel distinguishes Gemini authorization, initialization, client confirmation, tools and projects'
  $list = Invoke-RemoteTool $connection 'list_projects'
  Assert-Remote ($list.projects.Count -eq 0) 'empty new profile'
  $names = @()
  $page = @{}
  do {
    $result = Invoke-RemoteRpc $connection 'tools/list' $page
    $names += @($result.tools.name)
    $page = @{ cursor=$result['nextCursor'] }
    Assert-Remote ($names.Count -le 28) 'finite tool pages'
  } while ($page.cursor)
  Assert-Remote ($names.Count -eq 28 -and @($names | Sort-Object -Unique).Count -eq 28) 'all gateway tools through pagination'
  Write-Host 'PASS OAuth consent and PKCE over loopback, Gemini-compatible initialization, protocol versions and pagination'

  Invoke-LocalConfig @('access','alpha','gemini','read-only')
  Invoke-LocalConfig @('access','alpha-dev','private-ai','edit')
  $list = Invoke-RemoteTool $connection 'list_projects'
  $otherList = Invoke-RemoteTool $b 'list_projects'
  Assert-Remote ($list.projects.Count -eq 1 -and $list.projects[0].project -ceq 'alpha' -and
    $otherList.projects.Count -eq 1 -and $otherList.projects[0].project -ceq 'alpha-dev') 'disjoint project views'
  $read = Invoke-RemoteTool $connection 'read_project_text_file' @{project='alpha';path='marker.txt'}
  Assert-Remote ($read.content -ceq 'private-a' -and $read.revision.StartsWith('r1:')) 'project read with scoped revision'
  $access = Invoke-RemoteTool $connection 'get_project_capabilities' @{project='alpha'}
  Assert-Remote ($access.read -and !$access.edit -and !$access.shell) 'read-only project capabilities'
  $listing = Invoke-RemoteTool $connection 'list_project_files' @{project='alpha'}
  Assert-Remote ($listing.entries.path -ccontains 'marker.txt') 'file listing'
  $info = Invoke-RemoteTool $connection 'inspect_project_path' @{project='alpha';path='marker.txt'}
  Assert-Remote ($info.revision -ceq $read.revision) 'inspect scoped file revision'
  $search = Invoke-RemoteTool $connection 'search_project_text' @{project='alpha';query='private-a';outputMode='files'}
  Assert-Remote ($search.paths.Count -eq 1 -and $search.paths[0] -ceq 'marker.txt') 'search result'
  $batch = Invoke-RemoteTool $connection 'read_project_text_files' @{project='alpha';paths=@('marker.txt','sample.txt')}
  Assert-Remote ($batch.files[0].content -ceq $read.content -and $batch.files[1].content -ceq $sample) 'escaped UTF-8 batch result'
  $imageArgs = @{project='alpha';path='pixel.png'}
  $info = Invoke-RemoteTool $connection 'inspect_project_image' $imageArgs
  $image = Invoke-RemoteTool $connection 'read_project_image' $imageArgs
  Assert-Remote ($image.mimeType -ceq 'image/png' -and $image.revision -ceq $info.revision) 'image metadata'
  Write-Host 'PASS all nine read tools using only Gemini text blocks, with matching structured results'
  $caps = Invoke-RemoteTool $b 'get_project_capabilities' @{project='alpha-dev'}
  Assert-Remote ($caps.maxAccess -ceq 'read-only' -and !$caps.edit) 'launch ceiling'
  $write = @{project='alpha';path='new.txt';content='created'}
  Invoke-LocalConfig @('access','alpha','gemini','edit')
  $editable = Invoke-RemoteTool $connection 'get_project_capabilities' @{project='alpha'}
  Assert-Remote ($editable.edit -and !$editable.shell) 'updated edit permission'
  $null = Invoke-RemoteTool $connection 'write_project_text_file' $write
  Assert-Remote ([IO.File]::ReadAllText((Join-Path $project 'new.txt')) -ceq 'created') 'live permission change'
  Invoke-LocalConfig @('access','alpha','private-ai','read-only')
  $cross = Invoke-RemoteTool $b 'read_project_text_file' @{project='alpha';path='new.txt'}
  Assert-Remote ($cross.content -ceq 'created') 'exclusive idle lease handover'
  Write-Host 'PASS independent project grants, capped permissions, live edit and idle lease handover'

  if ($WithMxc) {
    Invoke-LocalConfig @('shell','alpha','enable')
    Invoke-LocalConfig @('access','alpha','gemini','sandboxed-exec')
    $run = Invoke-RemoteTool $connection 'execute_project_shell' @{
      project='alpha';command='if ($env:FORGEMCP_REMOTE_SENTINEL) { throw "leak" }; Get-Content .\marker.txt; Write-Output "remote-mxc-ok"'
    }
    Assert-Remote ($run.exitCode -eq 0 -and $run.stdout.Contains('remote-mxc-ok') -and $run.stdout.Contains('private-a')) 'remote shell'
    Invoke-LocalConfig @('shell','alpha','disable')
    Write-Host 'PASS simulated Gemini via HTTP, real Core and Windows MXC'
  }
  Invoke-LocalConfig @('access','alpha','gemini','off')
  Assert-Remote ((Invoke-RemoteTool $connection 'list_projects').projects.Count -eq 0) 'project removed from Gemini view'
  Invoke-LocalConfig @('remove','alpha','--confirm')
  Invoke-LocalConfig @('add',$project,'--alias','alpha')
  $remaining = Invoke-RemoteTool $b 'list_projects'
  Assert-Remote ($remaining.projects.Count -eq 1 -and $remaining.projects[0].project -ceq 'alpha-dev') 'no inheritance after alias reuse'

  $auth = "client_id=$($google.clientId)&client_secret=$($google.clientSecret)"
  $refresh = "$auth&grant_type=refresh_token&refresh_token=$($grant.refresh_token)"
  $rotated = (Invoke-Loopback $google '/token' 'POST' $refresh).json
  $connection.headers.Authorization = "Bearer $($rotated.access_token)"
  $null = Invoke-RemoteRpc $connection 'ping' @{}
  $null = Invoke-Loopback $google '/mcp' 'DELETE' $null $connection.headers 204
  $null = Invoke-Loopback $google '/revoke' 'POST' "$auth&token=$($rotated.refresh_token)"
  $revoked = $panel.ReadLineAsync()
  Assert-Remote ($revoked.Wait(3000) -and $revoked.Result -ceq 'gemini-revoked') 'panel acknowledges logout'
  $null = Invoke-Loopback $second '/mcp' 'DELETE' $null $b.headers 204
  Write-Host 'PASS alias reuse, token renewal, session deletion and logout'
  foreach ($proc in $processes) {
    $proc.StandardInput.Close()
    Assert-Remote ($proc.WaitForExit(9000) -and $proc.ExitCode -eq 0) 'adapter stopped on stdin EOF'
    Assert-Remote (!$proc.StandardError.ReadToEnd() -and !$proc.StandardOutput.ReadToEnd()) 'no repeated panel signals, transport logs or credentials'
  }
  Test-GeminiReconnect
} finally {
  foreach ($proc in $processes) {
    if (!$proc.HasExited) {
      $proc.StandardInput.Close()
      if (!$proc.WaitForExit(9000)) { $proc.Kill($true); $proc.WaitForExit() }
    }
    $proc.Dispose()
  }
  $http.Dispose()
  if (Test-Path -LiteralPath $lab) {
    $resolved = (Resolve-Path -LiteralPath $lab).Path
    if ([IO.Path]::GetDirectoryName($resolved) -ine $temp -or [IO.Path]::GetFileName($resolved) -cne $name -or
        (Get-Item -LiteralPath $resolved).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {
      throw 'Refusing to clean an unexpected test directory.'
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
  }
}

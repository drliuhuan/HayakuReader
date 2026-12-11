$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$directory = $env:HAYAKU_EDGE_DIRECTORY
$profile = Join-Path $directory 'edge-print-session'
$start = [Diagnostics.ProcessStartInfo]::new($env:HAYAKU_EDGE_EXECUTABLE)
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.Arguments = '--headless --disable-gpu --no-first-run --disable-background-networking --remote-debugging-port=0 --user-data-dir="' + $profile + '" about:blank'
$browser = [Diagnostics.Process]::Start($start)
$socket = [Net.WebSockets.ClientWebSocket]::new()
$timeout = [Threading.CancellationTokenSource]::new([TimeSpan]::FromSeconds(60))
$script:request = 0

function Invoke-PrintCommand($method, $parameters) {
    $id = ++$script:request
    $json = @{ id = $id; method = $method; params = $parameters } | ConvertTo-Json -Compress -Depth 8
    $message = [ArraySegment[byte]]::new([Text.Encoding]::UTF8.GetBytes($json))
    $null = $socket.SendAsync($message, [Net.WebSockets.WebSocketMessageType]::Text, $true, $timeout.Token).GetAwaiter().GetResult()
    $buffer = [byte[]]::new(65536)
    do {
        $received = [IO.MemoryStream]::new()
        try {
            do {
                $chunk = $socket.ReceiveAsync([ArraySegment[byte]]::new($buffer), $timeout.Token).GetAwaiter().GetResult()
                if ($chunk.MessageType -eq [Net.WebSockets.WebSocketMessageType]::Close) { throw 'Edge closed the print session.' }
                $received.Write($buffer, 0, $chunk.Count)
            } until ($chunk.EndOfMessage)
            $reply = [Text.Encoding]::UTF8.GetString($received.ToArray()) | ConvertFrom-Json
        } finally { $received.Dispose() }
    } until ($reply.id -eq $id)
    if ($reply.error) { throw "$method failed: $($reply.error.message)" }
    return $reply.result
}

try {
    $portFile = Join-Path $profile 'DevToolsActivePort'
    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    $port = 0
    do {
        $line = Get-Content -LiteralPath $portFile -TotalCount 1 -ErrorAction SilentlyContinue
        if ([int]::TryParse($line, [ref]$port) -and $port -gt 0 -and $port -le 65535) { break }
        if ($browser.HasExited) { throw "Edge ended before opening a print session ($($browser.ExitCode))." }
        if ([DateTime]::UtcNow -ge $deadline) { throw 'Edge did not open a print session.' }
        Start-Sleep -Milliseconds 75
    } while ($true)
    $web = [Net.WebClient]::new()
    try {
        $web.Proxy = $null
        $targets = $web.DownloadString("http://127.0.0.1:$port/json/list") | ConvertFrom-Json
    } finally { $web.Dispose() }
    $page = $targets | Where-Object { $_.type -eq 'page' -and $_.url -eq 'about:blank' } | Select-Object -First 1
    if (!$page -or $page.id -notmatch '^[0-9a-fA-F]+$') { throw 'Edge did not create an empty print page.' }
    $socket.ConnectAsync([Uri]"ws://127.0.0.1:$port/devtools/page/$($page.id)", $timeout.Token).GetAwaiter().GetResult()
    $url = $env:HAYAKU_EDGE_DOCUMENT
    $navigation = Invoke-PrintCommand 'Page.navigate' @{ url = $url }
    if ($navigation.errorText) { throw $navigation.errorText }
    $urlJson = ConvertTo-Json -Compress -InputObject $url
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $state = Invoke-PrintCommand 'Runtime.evaluate' @{ expression = "location.href === $urlJson && document.readyState === 'complete'"; returnByValue = $true }
        if ($state.result.value -eq $true) { break }
        if ([DateTime]::UtcNow -ge $deadline) { throw 'Edge did not finish loading the print page.' }
        Start-Sleep -Milliseconds 75
    } while ($true)
    $null = Invoke-PrintCommand 'Runtime.evaluate' @{ expression = 'document.fonts.ready.then(() => true)'; awaitPromise = $true; returnByValue = $true }
    $pdf = Invoke-PrintCommand 'Page.printToPDF' @{ preferCSSPageSize = $true; printBackground = $true; transferMode = 'ReturnAsStream' }
    if (!$pdf.stream) { throw 'Edge did not return a PDF stream.' }
    $file = [IO.File]::Create($env:HAYAKU_EDGE_PDF)
    try {
        do {
            $part = Invoke-PrintCommand 'IO.read' @{ handle = $pdf.stream; size = 1048576 }
            if ($part.data) {
                if (!$part.base64Encoded) { throw 'Edge returned non-binary PDF data.' }
                $bytes = [Convert]::FromBase64String($part.data)
                $file.Write($bytes, 0, $bytes.Length)
            }
        } until ($part.eof)
    } finally { $file.Dispose() }
    $null = Invoke-PrintCommand 'IO.close' @{ handle = $pdf.stream }
} finally {
    $socket.Dispose()
    $timeout.Dispose()
    if (!$browser.HasExited) { $browser.Kill(); $browser.WaitForExit() }
    $browser.Dispose()
}

<#
.SYNOPSIS
    S3 (I4): a minimal local update server for the VM.

.DESCRIPTION
    Serves the files of -Root (update.xml and the MARs written by
    Prepare-S3Payload.ps1) over plain HTTP on 127.0.0.1:<Port>. GET and HEAD,
    single-range "Range: bytes=a-b" requests (206 + Content-Range), which
    Firefox's incremental downloader uses (300000-byte chunks). One request per
    connection. No dependency beyond Windows PowerShell 5.1, no admin rights
    (a raw TcpListener, not HttpListener, so no URL ACL is needed).

    Every request is logged to the console and to <Root>\..\serve.log.
    Stop it with Ctrl+C (or -StopAfterSeconds for a smoke test).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\s3\Serve-Updates.ps1
#>
[CmdletBinding()]
param(
    [string]$Root = '',
    [int]$Port = 8000,
    [string]$Address = '127.0.0.1',
    [int]$StopAfterSeconds = 0,
    [string]$LogFile = ''
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Definition
if (-not $Root) { $Root = Join-Path $here 'www' }
$Root = (Resolve-Path $Root).Path
if (-not $LogFile) { $LogFile = Join-Path (Split-Path $Root -Parent) 'serve.log' }

function Write-ServeLog([string]$msg) {
    $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss.fff'), $msg
    Write-Host $line
    Add-Content -Path $LogFile -Value $line -Encoding ASCII
}

function Get-ContentType([string]$path) {
    switch -Regex ($path) {
        '\.xml$'  { return 'text/xml; charset=utf-8' }
        '\.json$' { return 'application/json' }
        '\.txt$'  { return 'text/plain; charset=utf-8' }
        default   { return 'application/octet-stream' }
    }
}

function Send-Head([System.IO.Stream]$stream, [string]$status, [hashtable]$headers) {
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append("HTTP/1.1 $status`r`n")
    foreach ($k in $headers.Keys) { [void]$sb.Append("${k}: $($headers[$k])`r`n") }
    [void]$sb.Append("Connection: close`r`n`r`n")
    $bytes = [System.Text.Encoding]::ASCII.GetBytes($sb.ToString())
    $stream.Write($bytes, 0, $bytes.Length)
}

function Handle-Client([System.Net.Sockets.TcpClient]$client) {
    $client.ReceiveTimeout = 10000
    $client.SendTimeout = 30000
    $stream = $client.GetStream()
    $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::ASCII, $false, 8192, $true)
    $requestLine = $reader.ReadLine()
    if (-not $requestLine) { return }
    $headers = @{}
    while ($true) {
        $h = $reader.ReadLine()
        if ($null -eq $h -or $h -eq '') { break }
        $i = $h.IndexOf(':')
        if ($i -gt 0) { $headers[$h.Substring(0, $i).Trim().ToLowerInvariant()] = $h.Substring($i + 1).Trim() }
    }
    $parts = $requestLine.Split(' ')
    $method = $parts[0]
    $target = if ($parts.Length -gt 1) { $parts[1] } else { '/' }
    $pathOnly = [System.Uri]::UnescapeDataString(($target -split '\?')[0]).TrimStart('/')
    $range = $headers['range']

    if ($method -ne 'GET' -and $method -ne 'HEAD') {
        Send-Head $stream '405 Method Not Allowed' @{ 'Content-Length' = '0' }
        Write-ServeLog "$method $target -> 405"
        return
    }
    $full = [System.IO.Path]::GetFullPath((Join-Path $Root $pathOnly))
    if (-not $full.StartsWith($Root, [System.StringComparison]::OrdinalIgnoreCase) -or
        -not (Test-Path -LiteralPath $full -PathType Leaf)) {
        Send-Head $stream '404 Not Found' @{ 'Content-Length' = '0' }
        Write-ServeLog "$method $target -> 404"
        return
    }
    $fi = Get-Item -LiteralPath $full
    $len = [int64]$fi.Length
    $first = [int64]0
    $last = $len - 1
    $status = '200 OK'
    $h = @{
        'Content-Type'  = (Get-ContentType $full)
        'Accept-Ranges' = 'bytes'
        'Last-Modified' = $fi.LastWriteTimeUtc.ToString('R')
        'ETag'          = ('"{0:x}-{1:x}"' -f $len, $fi.LastWriteTimeUtc.Ticks)
        'Cache-Control' = 'no-cache'
    }
    if ($range -and $range -match '^bytes=(\d*)-(\d*)$') {
        if ($Matches[1] -ne '') {
            $first = [int64]$Matches[1]
            if ($Matches[2] -ne '') { $last = [Math]::Min([int64]$Matches[2], $len - 1) }
        } elseif ($Matches[2] -ne '') {
            $first = [Math]::Max([int64]0, $len - [int64]$Matches[2])
        }
        if ($first -ge $len -or $first -gt $last) {
            Send-Head $stream '416 Range Not Satisfiable' @{ 'Content-Range' = "bytes */$len"; 'Content-Length' = '0' }
            Write-ServeLog "$method $target Range=$range -> 416"
            return
        }
        $status = '206 Partial Content'
        $h['Content-Range'] = "bytes $first-$last/$len"
    }
    $count = $last - $first + 1
    $h['Content-Length'] = "$count"
    Send-Head $stream $status $h
    if ($method -eq 'GET' -and $count -gt 0) {
        $fs = [System.IO.File]::Open($full, 'Open', 'Read', 'Read')
        try {
            [void]$fs.Seek($first, 'Begin')
            $buf = New-Object byte[] 65536
            $left = $count
            while ($left -gt 0) {
                $n = $fs.Read($buf, 0, [int][Math]::Min([int64]$buf.Length, $left))
                if ($n -le 0) { break }
                $stream.Write($buf, 0, $n)
                $left -= $n
            }
        } finally { $fs.Dispose() }
    }
    $rs = if ($range) { " Range=$range" } else { '' }
    Write-ServeLog "$method $target$rs -> $status ($count bytes)"
}

$listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Parse($Address), $Port)
$listener.Start()
Write-ServeLog "serving $Root on http://${Address}:$Port/ (Ctrl+C to stop)"
$deadline = if ($StopAfterSeconds -gt 0) { (Get-Date).AddSeconds($StopAfterSeconds) } else { [datetime]::MaxValue }
try {
    while ((Get-Date) -lt $deadline) {
        if (-not $listener.Pending()) { Start-Sleep -Milliseconds 25; continue }
        $client = $listener.AcceptTcpClient()
        try { Handle-Client $client }
        catch { Write-ServeLog "error: $($_.Exception.Message)" }
        finally { $client.Close() }
    }
} finally {
    $listener.Stop()
    Write-ServeLog 'stopped'
}

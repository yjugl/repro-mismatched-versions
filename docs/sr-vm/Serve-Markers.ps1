<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, unelevated: the
    session-marker server. Leave it running in its own console for the whole
    session (also after a checkpoint restore).

.DESCRIPTION
    Serves http://127.0.0.1:<Port>/bug1681745-repro/session/<run>/<i> exactly
    as the harness's marker does (updater.rs marker_body: title "seed <i>",
    Cache-Control: no-store, so a restored tab really requests it instead of
    loading it from the HTTP cache, SR-B3). Every request is logged to the
    console and to markers.log in the output root:
        time TAB method TAB path TAB pid TAB process image
    where pid is the process that owns the client socket (GetExtendedTcpTable).
    Start-Firefox.ps1 / Seed-DefaultProfile.ps1 read markers.log to count the
    seeded tabs a launch restored.
    Plain TcpListener, one request per connection, no admin rights, no URL ACL.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Serve-Markers.ps1
#>
[CmdletBinding()]
param(
    [int]$Port = 0,
    [int]$StopAfterSeconds = 0,
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$ini = @{}
$pi = Join-Path $here 'payload.ini'
if (Test-Path -LiteralPath $pi) {
    foreach ($l in Get-Content -LiteralPath $pi) { if ($l -match '^([^=\[]+)=(.*)$') { $ini[$Matches[1].Trim()] = $Matches[2].Trim() } }
}
if ($Port -le 0) { $Port = if ($ini['Port']) { [int]$ini['Port'] } else { 62400 } }
$root = if ($DryRunRoot) { [IO.Path]::GetFullPath($DryRunRoot) } else { $here }
New-Item -ItemType Directory -Force -Path $root | Out-Null
$log = Join-Path $root 'markers.log'

if (-not ('SrTcp' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class SrTcp {
    [DllImport("iphlpapi.dll")] static extern uint GetExtendedTcpTable(IntPtr t, ref int size, bool order, int af, int cls, uint reserved);
    static int Port(int raw) { return ((raw & 0xff) << 8) | ((raw >> 8) & 0xff); }
    // pid owning the IPv4 TCP connection localPort -> remotePort (0 = none)
    public static int Owner(int localPort, int remotePort) {
        int size = 0;
        GetExtendedTcpTable(IntPtr.Zero, ref size, false, 2, 5, 0);
        IntPtr buf = Marshal.AllocHGlobal(size + 4096);
        try {
            size += 4096;
            if (GetExtendedTcpTable(buf, ref size, false, 2, 5, 0) != 0) return -1;
            int n = Marshal.ReadInt32(buf);
            for (int i = 0; i < n; i++) {
                IntPtr row = new IntPtr(buf.ToInt64() + 4 + i * 24);
                if (Port(Marshal.ReadInt32(row, 8)) == localPort && Port(Marshal.ReadInt32(row, 16)) == remotePort)
                    return Marshal.ReadInt32(row, 20);
            }
            return 0;
        } finally { Marshal.FreeHGlobal(buf); }
    }
}
'@
}

function Write-MarkerLog([string]$line) {
    Write-Host $line
    $fs = [IO.File]::Open($log, 'Append', 'Write', 'ReadWrite')
    try { $b = [Text.Encoding]::UTF8.GetBytes($line + "`r`n"); $fs.Write($b, 0, $b.Length) } finally { $fs.Close() }
}

$listener = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, $Port)
$listener.Start(64)
Write-Host "marker server on http://127.0.0.1:$Port/ (log $log); Ctrl+C to stop"
$stopAt = if ($StopAfterSeconds -gt 0) { (Get-Date).AddSeconds($StopAfterSeconds) } else { [datetime]::MaxValue }
try {
    while ((Get-Date) -lt $stopAt) {
        if (-not $listener.Pending()) { Start-Sleep -Milliseconds 20; continue }
        $client = $listener.AcceptTcpClient()
        try {
            $client.ReceiveTimeout = 5000
            $stream = $client.GetStream()
            $buf = New-Object byte[] 16384
            $got = 0
            while ($got -lt $buf.Length) {
                $n = $stream.Read($buf, $got, $buf.Length - $got)
                if ($n -le 0) { break }
                $got += $n
                if ([Text.Encoding]::ASCII.GetString($buf, 0, $got).Contains("`r`n`r`n")) { break }
            }
            if ($got -eq 0) { continue }   # a port probe (Test-SrMarkerServer), no request
            $at = Get-Date
            $req = [Text.Encoding]::ASCII.GetString($buf, 0, $got)
            $first = ($req -split "`r`n")[0]
            $parts = $first -split ' '
            $method = if ($parts.Count -gt 0) { $parts[0] } else { '?' }
            $path = if ($parts.Count -gt 1) { $parts[1] } else { '' }
            $remote = [Net.IPEndPoint]$client.Client.RemoteEndPoint
            $ownerPid = [SrTcp]::Owner($remote.Port, $Port)
            $image = ''
            if ($ownerPid -gt 0) { try { $image = (Get-Process -Id $ownerPid -ErrorAction Stop).Path } catch { $image = '?' } }
            if ($path.StartsWith('/bug1681745-repro/session/')) {
                $i = (($path -split '[?#]')[0] -split '/')[-1] -replace '[^A-Za-z0-9._-]', ''
                $body = "<!DOCTYPE html><title>seed $i</title>bug1681745-repro session marker $i"
                $head = "HTTP/1.1 200 OK`r`nContent-Type: text/html`r`nCache-Control: no-store`r`nContent-Length: $([Text.Encoding]::UTF8.GetByteCount($body))`r`nConnection: close`r`n`r`n"
            } else {
                $body = 'not found'
                $head = "HTTP/1.1 404 Not Found`r`nContent-Type: text/plain`r`nContent-Length: $($body.Length)`r`nConnection: close`r`n`r`n"
            }
            $out = [Text.Encoding]::UTF8.GetBytes($head + $body)
            $stream.Write($out, 0, $out.Length)
            $stream.Flush()
            Write-MarkerLog ("{0}`t{1}`t{2}`t{3}`t{4}" -f $at.ToString('yyyy-MM-dd HH:mm:ss.fff'), $method, $path, $ownerPid, $image)
        } catch {
            Write-Host "request error: $($_.Exception.Message)"
        } finally { $client.Close() }
    }
} finally {
    $listener.Stop()
    Write-Host 'marker server stopped'
}

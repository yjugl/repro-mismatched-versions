<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, unelevated: one
    Firefox launch with NO profile arguments (real profile selection), watched
    and recorded in launches\<Label>.txt.

.DESCRIPTION
    Starts <install>\firefox.exe [-Arguments ...], records every window of the
    install's firefox.exe processes (downgrade dialog, message boxes, browser
    windows; dialog text through UI Automation), which profile it locks
    (parent.lock), the marker hits (Serve-Markers.ps1 must be running), the
    stamps and session files written, and profiles.ini / installs.ini before
    and after. Then it ends the launch (-Exit, see SrCommon.ps1
    Invoke-SrLaunch): clean = WM_CLOSE once the seed's markers are hit and the
    session was saved; leave = you close it yourself; kill.

    -Click NAME invokes a button through UI Automation (SR-F1's
    src/uia.rs, same method): Quit / Exit = the downgrade dialog's Exit,
    "Create New Profile" (VM only, BUG1681745_VM=1), "Restore Session" /
    "Start New Session" on about:sessionrestore, OK on a message box.

    Refused unless BUG1681745_VM=1 in a VM; -DryRunRoot <dir under work\> is
    the host dry run (explicit --profile, --new-instance, MOZ_NO_REMOTE=1).
    Exit code: 0 = the launch ran and any click happened; 1 = a click failed;
    2 = refused / error.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Start-Firefox.ps1 -Label SR1-03-dialog -Click "Create New Profile"
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Start-Firefox.ps1 -Label SR1-05-after-repair
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Start-Firefox.ps1 -Label SR8-refresh -Arguments "-reset-profile,-migration" -Exit leave
#>
[CmdletBinding()]
param(
    [string]$Label = 'launch',
    [string[]]$Arguments = @(),
    [string]$Click = '',
    [ValidateSet('clean', 'leave', 'kill')] [string]$Exit = 'clean',
    [int]$Settle = 25,
    [int]$Timeout = 180,
    [int]$ExpectHits = -1,
    [switch]$Headless,
    [string]$InstallDir = '',
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    # powershell -File passes "-a,-b" as one string: split on commas.
    $Arguments = @($Arguments | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
    $ctx = New-SrContext -What 'Start-Firefox.ps1' -InstallDir $InstallDir -DryRunRoot $DryRunRoot
    if (-not (Test-SrMarkerServer $ctx)) { Write-Warning "no marker server on 127.0.0.1:$($ctx.Port): restored tabs will not be counted (start Serve-Markers.ps1)" }
    $r = Invoke-SrLaunch -Ctx $ctx -Label $Label -Arguments $Arguments -Click $Click -Exit $Exit -Settle $Settle -Timeout $Timeout -ExpectHits $ExpectHits -Headless:$Headless
    if ($Click -and -not ($r.Click -and $r.Click.Clicked)) { exit 1 }
    exit 0
} catch {
    Write-Host "Start-Firefox.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

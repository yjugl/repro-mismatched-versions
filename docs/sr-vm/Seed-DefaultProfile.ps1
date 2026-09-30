<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, unelevated: seed
    the install's DEFAULT profile with N session-marker tabs, as the harness's
    --seed-session does for a work\ profile (SR-B3), and write
    session-seed.txt.

.DESCRIPTION
    Needs: the first launch done (the default profile exists), Firefox closed,
    Serve-Markers.ps1 running.
      1. Finds the profile a no-argument launch takes (installs.ini Default).
      2. prefs.js (Firefox closed; a copy goes to seed\prefs.before.js):
         browser.startup.page = -StartupPage (3 = "Open previous windows and
         tabs"), and toolkit.telemetry.server = http://127.0.0.1:9 (nothing
         listens there: the downgrade ping that the downgrade dialog writes
         to "Pending Pings" is never sent and stays on disk for the
         collector; -NoTelemetryRedirect to skip).
      3. Launches firefox.exe <N marker URLs> with no profile argument, waits
         for every marker hit and a recovery.jsonlz4 write, then closes the
         window (WM_CLOSE, a clean exit, SR-B2) and checks that
         sessionstore.jsonlz4 was written and the page pref kept.
      4. Writes session-seed.txt (the harness's SeedInfo layout: marker port,
         FROM, URLs; --session-report and --seed-from read it) and copies the
         profile's session files to seed\.

    Refused unless BUG1681745_VM=1 in a VM; -DryRunRoot <dir under work\> is
    the host dry run (its fake profile root, explicit --profile).
    Exit code 0 = the seed is good (all hits, clean exit, sessionstore.jsonlz4
    written, page kept); 1 = a check failed; 2 = refused / error.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Seed-DefaultProfile.ps1
#>
[CmdletBinding()]
param(
    [int]$Urls = 0,
    [int]$StartupPage = 3,
    [string]$Run = '',
    [switch]$NoTelemetryRedirect,
    [switch]$Force,
    [string]$InstallDir = '',
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    $ctx = New-SrContext -What 'Seed-DefaultProfile.ps1' -InstallDir $InstallDir -DryRunRoot $DryRunRoot
    if ($Urls -le 0) { $Urls = if ($ctx.PayloadIni.Contains('Urls')) { [int]$ctx.PayloadIni['Urls'] } else { 5 } }
    if (-not $Run) { $Run = if ($ctx.PayloadIni.Contains('Run')) { $ctx.PayloadIni['Run'] } else { 'vm-seed' } }
    $seedTxt = Join-Path $ctx.Root 'session-seed.txt'
    if ((Test-Path -LiteralPath $seedTxt) -and -not $Force) { throw "$seedTxt exists: this install is seeded already (-Force to seed again)" }
    if (-not (Test-SrMarkerServer $ctx)) { throw "no marker server on 127.0.0.1:$($ctx.Port): start Serve-Markers.ps1 first" }
    if ((Get-SrFirefox $ctx).Count -gt 0) { throw 'Firefox is running from the install: quit it first (menu > Exit)' }
    $prof = Get-SrInstallDefault $ctx
    if (-not $prof) { throw "no default profile in $($ctx.FirefoxRoot)\installs.ini: do the first launch first (Start-Firefox.ps1 -Label first-launch)" }
    if (-not $ctx.DryRun -and -not (Test-Path -LiteralPath (Join-Path $prof 'prefs.js'))) {
        throw "$prof has no prefs.js: do the first launch first (Start-Firefox.ps1 -Label first-launch)"
    }
    New-Item -ItemType Directory -Force -Path $prof | Out-Null
    Write-Host "default profile of the install: $prof"

    $seedDir = Join-Path $ctx.Root 'seed'
    New-Item -ItemType Directory -Force -Path $seedDir | Out-Null
    $prefs = Join-Path $prof 'prefs.js'
    if (Test-Path -LiteralPath $prefs) { Copy-Item -LiteralPath $prefs -Destination (Join-Path $seedDir 'prefs.before.js') -Force }
    $written = @("user_pref(`"browser.startup.page`", $StartupPage);")
    Set-SrPref $prof 'browser.startup.page' "$StartupPage"
    if (-not $NoTelemetryRedirect) {
        Set-SrPref $prof 'toolkit.telemetry.server' '"http://127.0.0.1:9"'
        $written += 'user_pref("toolkit.telemetry.server", "http://127.0.0.1:9");'
    }

    $urlList = @(1..$Urls | ForEach-Object { "http://127.0.0.1:$($ctx.Port)$SrSeedPrefix$Run/$_" })
    $r = Invoke-SrLaunch -Ctx $ctx -Label 'seed' -Arguments $urlList -Exit clean -Settle 45 -Timeout 150 -ExpectHits $Urls -WatchProfile $prof

    $checks = @()
    $ok = $true
    $checks += "marker hits: $($r.SeedHits)/$Urls"; if ($r.SeedHits -lt $Urls) { $ok = $false }
    $clean = ($r.CloseSent -and $r.Ended -like 'clean exit*')
    $checks += "exit: $($r.Ended)"; if (-not $clean) { $ok = $false }
    $ss = Join-Path $prof 'sessionstore.jsonlz4'
    $ssOk = (Test-Path -LiteralPath $ss) -and (Get-Item -LiteralPath $ss).LastWriteTime -ge $r.Start
    $checks += "sessionstore.jsonlz4 written by the seed: $ssOk"; if (-not $ssOk) { $ok = $false }
    $page = Get-SrPref $prof 'browser.startup.page'
    $checks += "prefs.js browser.startup.page after the seed: $page"; if ($page -ne "$StartupPage") { $ok = $false }
    $inUse = @($r.ProfilesInUse)
    $checks += "profile the seed launch locked: $($inUse -join ', ')"
    if ($inUse.Count -ne 1 -or $inUse[0] -ne $prof) { $ok = $false; $checks[-1] += '  <== not the default profile alone' }

    foreach ($f in Get-SrSessionFiles $prof) {
        $dst = Join-Path $seedDir $f.Name
        New-Item -ItemType Directory -Force -Path (Split-Path $dst -Parent) | Out-Null
        Copy-Item -LiteralPath (Join-Path $prof $f.Name) -Destination $dst -Force
    }

    $app = Get-SrAppIni $ctx.InstallDir
    $label = if ($ctx.PayloadIni.Contains('From')) { $ctx.PayloadIni['From'] } else { $app.Version }
    $lines = @(
        "session seed (SR1 VM, Seed-DefaultProfile.ps1) at $(Format-SrTime $r.Start) on $env:COMPUTERNAME$(if ($ctx.DryRun) { ' [dry run]' })"
        "marker port: $($ctx.Port)"
        "FROM: $label (version $($app.Version), app build ID $($app.BuildID), platform build ID $($app.PlatformBuildID), Milestone $($app.Milestone))"
        "install: $($ctx.InstallDir)"
        "profile: $prof (the install's default profile, no --profile on the command line)"
        "exit: clean (WM_CLOSE after the markers and a recovery write)"
        'prefs.js written before the first launch:'
    ) + ($written | ForEach-Object { "  $_" }) + @(
        "URLs ($Urls):"
    ) + ($urlList | ForEach-Object { "  $_" }) + @(
        "checks: $(if ($ok) { 'OK' } else { 'FAILED' })"
    ) + ($checks | ForEach-Object { "  $_" }) + @(
        "launch record: $($r.Record)"
    )
    Set-Content -LiteralPath $seedTxt -Value $lines -Encoding UTF8
    Write-Host ''
    Write-Host ($lines -join "`r`n")
    if (-not $ok) { Write-Warning 'the seed is not good: fix what failed and run again with -Force'; exit 1 }
    exit 0
} catch {
    Write-Host "Seed-DefaultProfile.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

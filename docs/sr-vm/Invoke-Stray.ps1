<#
.SYNOPSIS
    SR1 (SR1-prep), in the VM, unelevated: the D1
    stray on the real install. A headless firefox.exe with NO profile argument
    started from the install (TO tree in place, Set-InstallTree.ps1 -Tree to),
    killed as soon as the default profile's compatibility.ini changes.

.DESCRIPTION
    The D1 lockout (SR-D1: --pause-at commit:... --stray-exit kill
    --hold-draft) is a stray launched mid-update from the install directory,
    which stamps the profile with TO and is killed right after (no session
    write, SR-D1 acceptance), then the updater's rollback puts FROM back. On
    the real install the same profile end state comes from:
        Set-InstallTree.ps1 -Tree to        (elevated: the new binaries in place)
        Invoke-Stray.ps1                    (this script: real profile selection, TO stamp, kill)
        Set-InstallTree.ps1 -Tree from      (elevated: the rollback)
    -Exit write keeps the stray until its first recovery.jsonlz4 write (the
    SR-D2 kill-after-write shape: the stray restored and wrote the session).

    Refused unless BUG1681745_VM=1 in a VM; -DryRunRoot <dir under work\> is
    the host dry run. Exit code 0 = the stamp changed to the install's
    version; 1 = it did not; 2 = refused / error.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Invoke-Stray.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Invoke-Stray.ps1 -Exit write -Label SR2-stray-write
#>
[CmdletBinding()]
param(
    [ValidateSet('stamp', 'write')] [string]$Exit = 'stamp',
    [string]$Label = '',
    [int]$Timeout = 90,
    [switch]$Force,
    [string]$InstallDir = '',
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    $ctx = New-SrContext -What 'Invoke-Stray.ps1' -InstallDir $InstallDir -DryRunRoot $DryRunRoot
    if (-not $Label) { $Label = "stray-$Exit" }
    $app = Get-SrAppIni $ctx.InstallDir
    $to = Get-SrAppIni (Join-Path $ctx.Payload 'trees\to')
    if ($to.Version -and $app.BuildID -ne $to.BuildID -and -not $Force) {
        throw "the install is $($app.Version) ($($app.BuildID)), not the TO tree ($($to.Version), $($to.BuildID)): run Set-InstallTree.ps1 -Tree to first (-Force to stray anyway)"
    }
    $prof = Get-SrInstallDefault $ctx
    if (-not $prof) { throw 'no default profile: seed first' }
    $r = Invoke-SrLaunch -Ctx $ctx -Label $Label -Headless -Exit $Exit -Timeout $Timeout -WatchProfile $prof
    Write-Host "stamp of $prof`: $($r.Watch0.LastVersion) -> $($r.Watch1.LastVersion)"
    if ($r.Watch1.LastVersion -notlike "$($app.Version)_*") { Write-Warning "the profile is not stamped with the install's version $($app.Version)"; exit 1 }
    exit 0
} catch {
    Write-Host "Invoke-Stray.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

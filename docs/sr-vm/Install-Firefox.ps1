<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, ELEVATED: install
    FROM or TO with its full installer (silent, install.ini), uninstall, or
    put policies.json back.

.DESCRIPTION
    -Which from|to   runs installers\Firefox Setup <version>.exe /INI=install.ini
                     and waits (a TO install over the FROM tree is SR1's
                     "full TO installer" repair; a FROM install over a damaged
                     tree is SR8's "reinstall over the tree"), then copies
                     policies.json to <install>\distribution\.
    -Uninstall       runs <install>\uninstall\helper.exe /S and waits until the
                     uninstaller is done (firefox.exe gone, no Au_.exe left);
                     profiles are kept by the uninstaller (checked by the
                     collector).
    -PoliciesOnly    only copies policies.json.
    Every run appends to install-log.txt (output root): what ran, exit codes,
    application.ini Version / BuildID after, leftover files after an uninstall.

    VM only (BUG1681745_VM=1 in a VM, elevated): it changes Program Files, the
    registry and shortcuts. There is no dry run.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Install-Firefox.ps1 -Which from
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Install-Firefox.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [ValidateSet('', 'from', 'to')] [string]$Which = '',
    [switch]$Uninstall,
    [switch]$PoliciesOnly,
    [string]$InstallDir = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    $ctx = New-SrContext -What 'Install-Firefox.ps1' -InstallDir $InstallDir
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'run this elevated (Run as administrator)' }
    if (-not $Which -and -not $Uninstall -and -not $PoliciesOnly) { throw 'give -Which from|to, -Uninstall or -PoliciesOnly' }
    if ((Get-SrFirefox $ctx).Count -gt 0) { throw "Firefox is running from $($ctx.InstallDir): quit it first" }
    $log = Join-Path $ctx.Root 'install-log.txt'
    function Log([string]$m) { $l = "$(Format-SrTime (Get-Date)) $m"; Write-Host $l; Add-Content -LiteralPath $log -Value $l -Encoding UTF8 }

    if ($Uninstall) {
        $helper = Join-Path $ctx.InstallDir 'uninstall\helper.exe'
        if (-not (Test-Path -LiteralPath $helper)) { throw "no $helper" }
        Log "uninstall: `"$helper`" /S"
        $p = Start-Process -FilePath $helper -ArgumentList '/S' -Wait -PassThru
        Log "helper.exe exit code $($p.ExitCode); waiting for the uninstaller (Au_.exe) to finish"
        $deadline = (Get-Date).AddSeconds(180)
        do {
            Start-Sleep -Seconds 2
            $au = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Name -like 'Au_*' })
            $exe = Test-Path -LiteralPath (Join-Path $ctx.InstallDir 'firefox.exe')
        } while (($au.Count -gt 0 -or $exe) -and (Get-Date) -lt $deadline)
        $left = @(Get-ChildItem -LiteralPath $ctx.InstallDir -Recurse -Force -File -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName.Substring($ctx.InstallDir.Length).TrimStart('\') })
        Log "uninstall done (Au_ running: $($au.Count), firefox.exe present: $exe); $($left.Count) file(s) left in the install dir$(if ($left.Count) { ': ' + (($left | Select-Object -First 20) -join ', ') })"
    }

    if ($Which) {
        $version = $ctx.PayloadIni[$(if ($Which -eq 'from') { 'From' } else { 'To' })]
        $installer = Join-Path $ctx.Payload "installers\Firefox Setup $version.exe"
        if (-not (Test-Path -LiteralPath $installer)) { throw "no $installer" }
        $ini = Join-Path $ctx.Payload 'install.ini'
        $sig = Get-AuthenticodeSignature -LiteralPath $installer
        Log "install $Which ($version): `"$installer`" /INI=$ini   [signature $($sig.Status), $($sig.SignerCertificate.Subject)]"
        $p = Start-Process -FilePath $installer -ArgumentList "/INI=$ini" -Wait -PassThru
        $app = Get-SrAppIni $ctx.InstallDir
        Log "installer exit code $($p.ExitCode); application.ini Version $($app.Version) BuildID $($app.BuildID)"
    }

    $dist = Join-Path $ctx.InstallDir 'distribution'
    if (Test-Path -LiteralPath (Join-Path $ctx.InstallDir 'firefox.exe')) {
        $had = Test-Path -LiteralPath (Join-Path $dist 'policies.json')
        New-Item -ItemType Directory -Force -Path $dist | Out-Null
        Copy-Item -LiteralPath (Join-Path $ctx.Payload 'policies.json') -Destination (Join-Path $dist 'policies.json') -Force
        Log "policies.json -> $dist (was there before: $had)"
    }
    exit 0
} catch {
    Write-Host "Install-Firefox.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

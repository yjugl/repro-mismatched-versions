<#
.SYNOPSIS
    S3 (I4), host side: build the payload folder that is copied into the
    VM as C:\s3.

.DESCRIPTION
    Unelevated, runs on the host from the repo. Uses the MARs the harness
    already downloaded (downloads\) and the TO reference tree it extracted
    (install-base\, for the BuildID), so run the harness prepare once first:

        cargo run --release -- --from 156.0.1 --to 157.0 --candidates 1 --prepare-only

    Writes to -Out (default work\s3-payload):
      www\update.xml                     the update snippet (partial + complete)
      www\firefox-<from>-<to>.partial.mar, www\firefox-<to>.complete.mar
      policies.json                      AppUpdateURL + prefs, staging off
      policies-staging.json              the same with staging on (variant V2)
      install.ini                        full-installer options (with the service)
      payload.txt                        sizes and sha256/sha512 of everything
      the VM scripts (Serve-Updates, Setup-S3Vm, Watch-Updater, Collect-S3State)
      Firefox Setup <from>.exe           unless -NoInstallerDownload

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File docs\s3-vm\Prepare-S3Payload.ps1
.EXAMPLE
    # beta pair (real downgrade dialog instead of the release G18 crash):
    powershell -ExecutionPolicy Bypass -File docs\s3-vm\Prepare-S3Payload.ps1 -From 156.0b5 -To 157.0b1 -Build 0 -Out work\s3-payload-beta
#>
[CmdletBinding()]
param(
    [string]$Repo = '',
    [string]$From = '156.0.1',
    [string]$To = '157.0',
    # --candidates build number of the TO side (0 = releases/, no -build<N>).
    [int]$Build = 1,
    [ValidateSet('both', 'complete', 'partial')]
    [string]$Patches = 'both',
    [int]$Port = 8000,
    [string]$InstallDir = 'C:\Program Files\Mozilla Firefox',
    [string]$Out = '',
    [switch]$NoInstallerDownload
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Definition
if (-not $Repo) { $Repo = (Resolve-Path (Join-Path $here '..\..')).Path }
if (-not $Out) { $Out = Join-Path $Repo 'work\s3-payload' }
$suffix = if ($Build -gt 0) { "-build$Build" } else { '' }
$downloads = Join-Path $Repo 'downloads'
$partialSrc = Join-Path $downloads "firefox-$From-$To$suffix.partial.mar"
$completeSrc = Join-Path $downloads "firefox-$To$suffix.complete.mar"
$toBase = Join-Path $Repo "install-base\firefox-$To$suffix"

foreach ($p in @($partialSrc, $completeSrc, (Join-Path $toBase 'application.ini'))) {
    if (-not (Test-Path -LiteralPath $p)) {
        $cand = if ($Build -gt 0) { " --candidates $Build" } else { '' }
        throw "missing $p; run: cargo run --release -- --from $From --to $To$cand --prepare-only"
    }
}

$ini = Get-Content -LiteralPath (Join-Path $toBase 'application.ini')
$buildId = (($ini | Where-Object { $_ -match '^BuildID=' }) -replace '^BuildID=', '').Trim()
$version = (($ini | Where-Object { $_ -match '^Version=' }) -replace '^Version=', '').Trim()
if ($version -ne $To) { throw "application.ini of $toBase says Version=$version, expected $To" }
$channel = if ($To -match 'b\d+$') { 'beta' } else { 'release' }

$www = Join-Path $Out 'www'
New-Item -ItemType Directory -Force -Path $www | Out-Null

$partialName = "firefox-$From-$To.partial.mar"
$completeName = "firefox-$To.complete.mar"
$served = @()
if ($Patches -ne 'partial') {
    Copy-Item -LiteralPath $completeSrc -Destination (Join-Path $www $completeName) -Force
    $served += @{ type = 'complete'; name = $completeName }
} else { Remove-Item -LiteralPath (Join-Path $www $completeName) -ErrorAction SilentlyContinue }
if ($Patches -ne 'complete') {
    Copy-Item -LiteralPath $partialSrc -Destination (Join-Path $www $partialName) -Force
    $served += @{ type = 'partial'; name = $partialName }
} else { Remove-Item -LiteralPath (Join-Path $www $partialName) -ErrorAction SilentlyContinue }

# update.xml as Balrog serves it (hashFunction/hashValue are no longer read by
# UpdateService, so they are omitted; size is checked after the download).
$patchLines = foreach ($s in $served) {
    $len = (Get-Item -LiteralPath (Join-Path $www $s.name)).Length
    "    <patch type=`"$($s.type)`" URL=`"http://127.0.0.1:$Port/$($s.name)`" size=`"$len`"/>"
}
$xml = @(
    '<?xml version="1.0" encoding="UTF-8"?>'
    '<updates>'
    "  <update type=`"minor`" displayVersion=`"$To`" appVersion=`"$To`" platformVersion=`"$To`" buildID=`"$buildId`" detailsURL=`"https://www.mozilla.org/firefox/$To/releasenotes/`">"
) + $patchLines + @(
    '  </update>'
    '</updates>'
)
[System.IO.File]::WriteAllText((Join-Path $www 'update.xml'), (($xml -join "`r`n") + "`r`n"), (New-Object System.Text.UTF8Encoding($false)))

function Write-Policies([string]$path, [bool]$staging) {
    $s = if ($staging) { 'true' } else { 'false' }
    $json = @"
{
  "policies": {
    "AppUpdateURL": "http://127.0.0.1:$Port/update.xml",
    "AppAutoUpdate": true,
    "BackgroundAppUpdate": false,
    "DisableTelemetry": true,
    "DisableDefaultBrowserAgent": true,
    "DontCheckDefaultBrowser": true,
    "OverrideFirstRunPage": "",
    "OverridePostUpdatePage": "",
    "Preferences": {
      "app.update.staging.enabled": { "Value": $s, "Status": "locked" },
      "app.update.BITS.enabled": { "Value": false, "Status": "locked" },
      "app.update.log": { "Value": true, "Status": "locked" },
      "app.update.log.file": { "Value": true, "Status": "locked" },
      "datareporting.policy.dataSubmissionEnabled": { "Value": false, "Status": "locked" }
    }
  }
}
"@
    [System.IO.File]::WriteAllText($path, $json.Replace("`n", "`r`n").Replace("`r`r", "`r"), (New-Object System.Text.UTF8Encoding($false)))
}
Write-Policies (Join-Path $Out 'policies.json') $false
Write-Policies (Join-Path $Out 'policies-staging.json') $true

$installIni = @"
[Install]
InstallDirectoryPath=$InstallDir
MaintenanceService=true
TaskbarShortcut=false
DesktopShortcut=true
StartMenuShortcut=true
PrivateBrowsingShortcut=false
RegisterDefaultAgent=false
OptionalExtensions=false
"@
[System.IO.File]::WriteAllText((Join-Path $Out 'install.ini'), $installIni.Replace("`n", "`r`n").Replace("`r`r", "`r"), [System.Text.Encoding]::ASCII)

foreach ($f in @('Serve-Updates.ps1', 'Setup-S3Vm.ps1', 'Watch-Updater.ps1', 'Collect-S3State.ps1')) {
    Copy-Item -LiteralPath (Join-Path $here $f) -Destination (Join-Path $Out $f) -Force
}

$installerName = "Firefox Setup $From.exe"
$installer = Join-Path $Out $installerName
if (-not $NoInstallerDownload -and -not (Test-Path -LiteralPath $installer)) {
    $url = "https://ftp.mozilla.org/pub/firefox/releases/$From/win64/en-US/Firefox%20Setup%20$From.exe"
    Write-Host "downloading $url"
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $url -OutFile "$installer.part" -UseBasicParsing
    Move-Item -LiteralPath "$installer.part" -Destination $installer -Force
}

$lines = @(
    "S3 payload, $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), repo $Repo"
    "FROM $From  TO $To$suffix  channel $channel  TO BuildID $buildId  patches: $Patches"
    "update URL http://127.0.0.1:$Port/update.xml  install dir $InstallDir"
    ''
)
Get-ChildItem -LiteralPath $Out -Recurse -File | Where-Object { $_.Name -ne 'payload.txt' -and $_.Name -notlike '*.part' } | Sort-Object FullName | ForEach-Object {
    $rel = $_.FullName.Substring($Out.Length).TrimStart('\')
    $sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $line = '{0,12}  sha256 {1}  {2}' -f $_.Length, $sha256, $rel
    if ($_.Extension -eq '.mar') {
        $line += "`r`n              sha512 " + (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA512).Hash.ToLowerInvariant()
    }
    $lines += $line
}
[System.IO.File]::WriteAllText((Join-Path $Out 'payload.txt'), (($lines -join "`r`n") + "`r`n"), [System.Text.Encoding]::ASCII)
Write-Host "payload ready: $Out"
Get-Content -LiteralPath (Join-Path $Out 'payload.txt')

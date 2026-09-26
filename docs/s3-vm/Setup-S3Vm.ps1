<#
.SYNOPSIS
    S3 (I4), in the VM, elevated (the operator's admin account): install
    Firefox <from> with the full installer (and so the Maintenance Service),
    put policies.json in place and check the result.

.DESCRIPTION
    Run from the payload folder (C:\s3). Steps:
      1. "Firefox Setup <from>.exe" /INI=C:\s3\install.ini  (silent, waits)
      2. copies policies.json (or policies-staging.json with -Staging) to
         <install>\distribution\policies.json
      3. checks: application.ini Version, the MozillaMaintenance service, the
         HKLM\SOFTWARE\Mozilla\MaintenanceService registry (Installed=1 and a
         key with the install dir's certificate data), cdb.exe, and that the
         throwaway user cannot write into the install dir.
    Re-run with -PoliciesOnly to switch between the two policy files.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\s3\Setup-S3Vm.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\s3\Setup-S3Vm.ps1 -PoliciesOnly -Staging
#>
[CmdletBinding()]
param(
    [string]$Payload = '',
    [string]$InstallDir = 'C:\Program Files\Mozilla Firefox',
    [string]$From = '',
    [switch]$Staging,
    [switch]$PoliciesOnly,
    [string]$User = ''
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Definition
if (-not $Payload) { $Payload = $here }
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'run this elevated (Run as administrator)'
}

if (-not $PoliciesOnly) {
    $installer = if ($From) { Join-Path $Payload "Firefox Setup $From.exe" } else {
        (Get-ChildItem -LiteralPath $Payload -Filter 'Firefox Setup *.exe' | Select-Object -First 1).FullName
    }
    if (-not $installer -or -not (Test-Path -LiteralPath $installer)) { throw "no 'Firefox Setup <from>.exe' in $Payload" }
    $sig = Get-AuthenticodeSignature -LiteralPath $installer
    Write-Host "installer: $installer ($($sig.Status), $($sig.SignerCertificate.Subject))"
    $iniPath = Join-Path $Payload 'install.ini'
    Write-Host "running: `"$installer`" /INI=$iniPath"
    $p = Start-Process -FilePath $installer -ArgumentList "/INI=$iniPath" -Wait -PassThru
    Write-Host "installer exit code $($p.ExitCode)"
}

$policySrc = if ($Staging) { Join-Path $Payload 'policies-staging.json' } else { Join-Path $Payload 'policies.json' }
$dist = Join-Path $InstallDir 'distribution'
New-Item -ItemType Directory -Force -Path $dist | Out-Null
Copy-Item -LiteralPath $policySrc -Destination (Join-Path $dist 'policies.json') -Force
Write-Host "policies: $policySrc -> $dist\policies.json"

Write-Host ''
Write-Host '== checks =='
$app = Get-Content -LiteralPath (Join-Path $InstallDir 'application.ini') -ErrorAction SilentlyContinue
Write-Host ('application.ini: ' + (($app | Where-Object { $_ -match '^(Version|BuildID)=' }) -join '  '))
& sc.exe query MozillaMaintenance | Out-Host
& sc.exe qc MozillaMaintenance | Out-Host
try {
    $mms = Get-ItemProperty -Path 'HKLM:\SOFTWARE\Mozilla\MaintenanceService' -ErrorAction Stop
    Write-Host "HKLM\SOFTWARE\Mozilla\MaintenanceService Installed=$($mms.Installed)"
    Get-ChildItem -Path 'HKLM:\SOFTWARE\Mozilla\MaintenanceService' | ForEach-Object {
        Write-Host "  key $($_.PSChildName)"
        Get-ChildItem -Path $_.PSPath | ForEach-Object {
            $v = Get-ItemProperty -Path $_.PSPath
            Write-Host "    $($_.PSChildName): name=$($v.name) issuer=$($v.issuer)"
        }
    }
} catch { Write-Warning "maintenance service registry missing: $($_.Exception.Message)" }
$mmsDir = Join-Path ${env:ProgramFiles(x86)} 'Mozilla Maintenance Service'
Write-Host "maintenance service dir: $mmsDir"
Get-ChildItem -LiteralPath $mmsDir -Recurse -ErrorAction SilentlyContinue | Select-Object FullName, Length | Format-Table -AutoSize | Out-Host
$cdb = @(
    (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers\x64\cdb.exe'),
    (Join-Path $env:ProgramFiles 'Windows Kits\10\Debuggers\x64\cdb.exe')
) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if ($cdb) { Write-Host "cdb: $cdb" } else { Write-Warning 'cdb.exe not found: install "Debugging Tools for Windows" (Windows SDK) before the K1 run' }
if ($User) {
    $acl = (Get-Acl -LiteralPath $InstallDir).Access | Where-Object {
        $_.IdentityReference -match "\\$User$|Users$|Everyone$|Authenticated Users$" -and
        ($_.FileSystemRights.ToString() -match 'Write|Modify|FullControl')
    }
    if ($acl) { Write-Warning "$User may be able to write to ${InstallDir}: the updater would not need the service" }
    else { Write-Host "$User has no write access to $InstallDir (the update needs the service or UAC)" }
}

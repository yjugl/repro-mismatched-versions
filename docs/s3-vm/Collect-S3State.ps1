<#
.SYNOPSIS
    S3 (I4), in the VM, elevated: snapshot everything the analysis needs
    into <Out>\<Step>\, in a layout the harness reads directly.

.DESCRIPTION
    Run it at every step of the S3 run (and Watch-Updater.ps1 -CollectOnHit
    runs it right after the K1 kill). Elevated, because the service's
    UpdateLogs, logs and WER reports are admin/SYSTEM-owned; pass -User for
    the throwaway account whose Firefox profile is collected (an elevated
    console may run as another account, so $env:APPDATA is not used).

    <Out>\<Step>\
      install\            robocopy of the install dir (incl. *.moz-backup,
                          *.moz-draft, tobedeleted\, updated\), for
                          --classify / --profile-status
      install-listing.txt every file of the install dir: size, mtime, sha256
      ffprofile\          the default profile's compatibility.ini, times.json,
                          prefs.js, update_messages*.log (+ a crashes\ copy)
      profiles\           profiles.ini, installs.ini
      updroot\            C:\ProgramData\Mozilla-1de4eec8-...\updates\ (every
                          file but *.mar: update.status, update.log,
                          update-elevated.log, last-update*.log,
                          backup-update*.log, active-update.xml, updates.xml, ...)
      mar-listing.txt     the MARs there: size + sha256
      mms\UpdateLogs\     the service/elevated updater's secure output
                          (<hash>.status, <hash>.log, <hash>.id)
      mms\logs\           maintenanceservice*.log
      mms\update-listing.txt  the service's copy of updater.exe (version, sha256)
      crash\              Crash Reports\ of the user, CrashDumps, WER reports
                          for firefox.exe / updater.exe
      events.txt          Application/System events of the last -EventHours
      state.txt           time, service state, registry, processes, Defender,
                          update.status, backups present, app.update.* prefs
      note.txt            -Note (what the operator saw: UAC, dialogs, crash)

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\s3\Collect-S3State.ps1 -Step main-01-ready -User s3user -Note "update downloaded, Firefox closed"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)] [string]$Step,
    [string]$Out = '',
    [string]$InstallDir = 'C:\Program Files\Mozilla Firefox',
    [string]$User = '',
    [string]$Note = '',
    [int]$EventHours = 6,
    [string]$UpdRoot = (Join-Path $env:ProgramData 'Mozilla-1de4eec8-1241-4177-a864-e594e8d1fb38\updates'),
    [string]$MmsDir = (Join-Path ${env:ProgramFiles(x86)} 'Mozilla Maintenance Service'),
    [switch]$NoInstallCopy
)

$ErrorActionPreference = 'Continue'
$here = Split-Path -Parent $MyInvocation.MyCommand.Definition
if (-not $Out) { $Out = Join-Path $here 'collect' }
$dest = Join-Path $Out $Step
if (Test-Path -LiteralPath $dest) {
    $i = 2
    while (Test-Path -LiteralPath "$dest-$i") { $i++ }
    $dest = "$dest-$i"
}
New-Item -ItemType Directory -Force -Path $dest | Out-Null
$state = Join-Path $dest 'state.txt'
function Add-State([string]$text) { Add-Content -LiteralPath $state -Value $text -Encoding UTF8 }
function Add-Section([string]$title) { Add-State ''; Add-State "== $title ==" }

function Write-Listing([string]$root, [string]$file, [string]$filter = '*', [string[]]$exclude = @()) {
    $lines = @()
    if (Test-Path -LiteralPath $root) {
        Get-ChildItem -LiteralPath $root -Recurse -Force -File -Filter $filter -ErrorAction SilentlyContinue |
            Where-Object { $n = $_.Name; -not ($exclude | Where-Object { $n -like $_ }) } |
            Sort-Object FullName | ForEach-Object {
                $h = try { (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant() } catch { 'unreadable: ' + $_.Exception.Message }
                $lines += '{0,12}  {1}  {2}  {3}' -f $_.Length, $_.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss.fff'), $h, $_.FullName.Substring($root.Length).TrimStart('\')
            }
    } else { $lines += "(missing: $root)" }
    Set-Content -LiteralPath $file -Value $lines -Encoding UTF8
}

$now = Get-Date
Add-State "S3 collect step '$Step' at $($now.ToString('yyyy-MM-dd HH:mm:ss.fff')) by $([Security.Principal.WindowsIdentity]::GetCurrent().Name) on $env:COMPUTERNAME"
if ($Note) { Set-Content -LiteralPath (Join-Path $dest 'note.txt') -Value $Note -Encoding UTF8 }

# --- install dir -----------------------------------------------------------
Write-Listing $InstallDir (Join-Path $dest 'install-listing.txt')
if (-not $NoInstallCopy -and (Test-Path -LiteralPath $InstallDir)) {
    & robocopy.exe $InstallDir (Join-Path $dest 'install') /E /COPY:DT /DCOPY:T /R:0 /W:0 /XJ /NFL /NDL /NJH /NP | Out-Null
    Add-State "install copy: robocopy exit $LASTEXITCODE (0-7 = ok)"
}
Add-Section 'install dir: backups, drafts, tobedeleted, updated'
Get-ChildItem -LiteralPath $InstallDir -Recurse -Force -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -like '*.moz-backup' -or $_.Name -like '*.moz-draft' -or $_.Name -like '*.moz-callback' -or $_.FullName -match '\\(tobedeleted|updated)(\\|$)' } |
    ForEach-Object { Add-State ('{0,12}  {1}' -f $(if ($_.PSIsContainer) { '<dir>' } else { $_.Length }), $_.FullName) }
$app = Get-Content -LiteralPath (Join-Path $InstallDir 'application.ini') -ErrorAction SilentlyContinue
Add-State ('application.ini: ' + (($app | Where-Object { $_ -match '^(Version|BuildID)=' }) -join '  '))
foreach ($f in 'firefox.exe', 'xul.dll', 'updater.exe', 'mozglue.dll') {
    $p = Join-Path $InstallDir $f
    if (Test-Path -LiteralPath $p) { Add-State ("{0}: FileVersion {1}" -f $f, (Get-Item -LiteralPath $p).VersionInfo.FileVersion) }
    else { Add-State "${f}: MISSING" }
}

# --- update root (UpdRootD) --------------------------------------------------
$updBase = $UpdRoot
if (Test-Path -LiteralPath $updBase) {
    & robocopy.exe $updBase (Join-Path $dest 'updroot') /E /COPY:DT /R:0 /W:0 /XF *.mar /NFL /NDL /NJH /NP | Out-Null
    Write-Listing $updBase (Join-Path $dest 'mar-listing.txt') '*.mar'
    Add-Section "update root $updBase"
    Get-ChildItem -LiteralPath $updBase -Recurse -Force -File -ErrorAction SilentlyContinue | Sort-Object FullName | ForEach-Object {
        Add-State ('{0,12}  {1}  {2}' -f $_.Length, $_.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss.fff'), $_.FullName.Substring($updBase.Length))
    }
    Get-ChildItem -LiteralPath $updBase -Recurse -Force -Filter 'update.status' -ErrorAction SilentlyContinue | ForEach-Object {
        Add-State ("update.status {0}: {1}" -f $_.FullName, ((Get-Content -LiteralPath $_.FullName -Raw) -replace '\s+$', ''))
    }
} else { Add-State "(no update root at $updBase)" }

# --- Maintenance Service -----------------------------------------------------
$mms = $MmsDir
foreach ($sub in 'UpdateLogs', 'logs') {
    $src = Join-Path $mms $sub
    if (Test-Path -LiteralPath $src) { & robocopy.exe $src (Join-Path $dest "mms\$sub") /E /COPY:DT /R:0 /W:0 /NFL /NDL /NJH /NP | Out-Null }
}
$svcUpd = Join-Path $mms 'update'
$ml = @()
Get-ChildItem -LiteralPath $svcUpd -Force -File -ErrorAction SilentlyContinue | ForEach-Object {
    $ml += '{0,12}  {1}  {2}  FileVersion {3}  {4}' -f $_.Length, $_.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss.fff'), (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.VersionInfo.FileVersion, $_.Name
}
New-Item -ItemType Directory -Force -Path (Join-Path $dest 'mms') | Out-Null
Set-Content -LiteralPath (Join-Path $dest 'mms\update-listing.txt') -Value $ml -Encoding UTF8
Add-Section 'Maintenance Service'
Add-State ((& sc.exe query MozillaMaintenance) -join "`r`n")
Add-State ((& sc.exe qc MozillaMaintenance) -join "`r`n")
try {
    Add-State ("HKLM\SOFTWARE\Mozilla\MaintenanceService Installed=" + (Get-ItemProperty -Path 'HKLM:\SOFTWARE\Mozilla\MaintenanceService' -ErrorAction Stop).Installed)
    Get-ChildItem -Path 'HKLM:\SOFTWARE\Mozilla\MaintenanceService' -Recurse | ForEach-Object { Add-State ("  " + $_.Name) }
} catch { Add-State "(no MaintenanceService registry key)" }
Get-ChildItem -LiteralPath (Join-Path $mms 'UpdateLogs') -Filter '*.status' -ErrorAction SilentlyContinue | ForEach-Object {
    Add-State ("secure {0}: {1}" -f $_.Name, ((Get-Content -LiteralPath $_.FullName -Raw) -replace '\s+$', ''))
}

# --- profile -----------------------------------------------------------------
$userRoot = if ($User) { Join-Path (Split-Path $env:PUBLIC -Parent) $User } else { $env:USERPROFILE }
$ffRoot = Join-Path $userRoot 'AppData\Roaming\Mozilla\Firefox'
Add-Section "profile ($ffRoot)"
if (Test-Path -LiteralPath $ffRoot) {
    New-Item -ItemType Directory -Force -Path (Join-Path $dest 'profiles') | Out-Null
    foreach ($f in 'profiles.ini', 'installs.ini') {
        $p = Join-Path $ffRoot $f
        if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination (Join-Path $dest 'profiles') }
    }
    # The default profile of this install (installs.ini Default=), else the newest.
    $profDir = $null
    $installs = Get-Content -LiteralPath (Join-Path $ffRoot 'installs.ini') -ErrorAction SilentlyContinue
    $def = ($installs | Where-Object { $_ -match '^Default=' } | Select-Object -First 1)
    if ($def) {
        $rel = ($def -replace '^Default=', '').Trim().Replace('/', '\')
        $cand = Join-Path $ffRoot $rel
        if (Test-Path -LiteralPath $cand) { $profDir = $cand }
    }
    if (-not $profDir) {
        $profDir = (Get-ChildItem -LiteralPath (Join-Path $ffRoot 'Profiles') -Directory -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName
    }
    if ($profDir) {
        Add-State "default profile: $profDir"
        $pd = Join-Path $dest 'ffprofile'
        New-Item -ItemType Directory -Force -Path $pd | Out-Null
        foreach ($f in 'compatibility.ini', 'times.json', 'prefs.js', 'update_messages.log', 'update_messages_old.log', 'parent.lock') {
            $p = Join-Path $profDir $f
            if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination $pd -ErrorAction SilentlyContinue }
        }
        $crashes = Join-Path $profDir 'crashes'
        if (Test-Path -LiteralPath $crashes) { & robocopy.exe $crashes (Join-Path $pd 'crashes') /E /COPY:DT /R:0 /W:0 /NFL /NDL /NJH /NP | Out-Null }
        $compat = Get-Content -LiteralPath (Join-Path $profDir 'compatibility.ini') -ErrorAction SilentlyContinue
        Add-State ('compatibility.ini: ' + (($compat | Where-Object { $_ -match '^(LastVersion|LastPlatformDir)=' }) -join '  '))
        Get-Content -LiteralPath (Join-Path $profDir 'prefs.js') -ErrorAction SilentlyContinue |
            Where-Object { $_ -match '"app\.update\.' } | ForEach-Object { Add-State "prefs.js: $_" }
    } else { Add-State '(no profile yet)' }
} else { Add-State "(no $ffRoot)" }

# --- crash reports -----------------------------------------------------------
$cr = Join-Path $dest 'crash'
$crSrc = Join-Path $ffRoot 'Crash Reports'
if (Test-Path -LiteralPath $crSrc) { & robocopy.exe $crSrc (Join-Path $cr 'Crash Reports') /E /COPY:DT /R:0 /W:0 /NFL /NDL /NJH /NP | Out-Null }
$dumps = Join-Path $userRoot 'AppData\Local\CrashDumps'
if (Test-Path -LiteralPath $dumps) { & robocopy.exe $dumps (Join-Path $cr 'CrashDumps') firefox*.dmp updater*.dmp /COPY:DT /R:0 /W:0 /NFL /NDL /NJH /NP | Out-Null }
foreach ($w in (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportArchive'), (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportQueue'), (Join-Path $userRoot 'AppData\Local\Microsoft\Windows\WER\ReportArchive')) {
    Get-ChildItem -LiteralPath $w -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match 'firefox|updater' -and $_.LastWriteTime -gt $now.AddHours(-$EventHours) } |
        ForEach-Object { & robocopy.exe $_.FullName (Join-Path $cr "WER\$($_.Name)") /E /COPY:DT /R:0 /W:0 /NFL /NDL /NJH /NP | Out-Null }
}

# --- events --------------------------------------------------------------
$ev = @()
$since = $now.AddHours(-$EventHours)
try {
    $ev += Get-WinEvent -FilterHashtable @{ LogName = 'Application'; StartTime = $since } -ErrorAction Stop |
        Where-Object { $_.ProviderName -in 'Application Error', 'Windows Error Reporting', 'Application Hang', 'MozillaMaintenance' -or $_.Message -match 'firefox|updater|Mozilla' } |
        ForEach-Object { '{0} [{1} {2}] {3}' -f $_.TimeCreated.ToString('yyyy-MM-dd HH:mm:ss.fff'), $_.ProviderName, $_.Id, ($_.Message -replace '\s+', ' ') }
} catch { $ev += "Application log: $($_.Exception.Message)" }
try {
    $ev += Get-WinEvent -FilterHashtable @{ LogName = 'System'; StartTime = $since } -ErrorAction Stop |
        Where-Object { $_.Message -match 'Mozilla|unexpected|shut down|Kernel-Power' -or $_.ProviderName -eq 'Microsoft-Windows-Kernel-Power' } |
        ForEach-Object { '{0} [{1} {2}] {3}' -f $_.TimeCreated.ToString('yyyy-MM-dd HH:mm:ss.fff'), $_.ProviderName, $_.Id, ($_.Message -replace '\s+', ' ') }
} catch { $ev += "System log: $($_.Exception.Message)" }
Set-Content -LiteralPath (Join-Path $dest 'events.txt') -Value $ev -Encoding UTF8

# --- processes, Defender, OS -------------------------------------------------
Add-Section 'processes'
Get-CimInstance Win32_Process | Where-Object { $_.Name -match '^(firefox|updater|maintenanceservice|cdb)\.exe$' } | ForEach-Object {
    Add-State ('{0,6} parent {1,6} {2}  {3}' -f $_.ProcessId, $_.ParentProcessId, $_.ExecutablePath, $_.CommandLine)
}
Add-Section 'environment'
try { $mp = Get-MpComputerStatus -ErrorAction Stop; Add-State "Defender: RealTimeProtectionEnabled=$($mp.RealTimeProtectionEnabled) AMServiceEnabled=$($mp.AMServiceEnabled)" } catch { Add-State 'Defender: unknown' }
$os = Get-CimInstance Win32_OperatingSystem
Add-State "OS: $($os.Caption) $($os.Version) build $($os.BuildNumber), last boot $($os.LastBootUpTime)"
$uac = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -ErrorAction SilentlyContinue
Add-State "UAC: EnableLUA=$($uac.EnableLUA) ConsentPromptBehaviorAdmin=$($uac.ConsentPromptBehaviorAdmin) ConsentPromptBehaviorUser=$($uac.ConsentPromptBehaviorUser) PromptOnSecureDesktop=$($uac.PromptOnSecureDesktop)"

Write-Host "collected '$Step' -> $dest"

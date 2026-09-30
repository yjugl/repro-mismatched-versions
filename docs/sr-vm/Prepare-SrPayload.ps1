<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), host side: build the payload
    folder that is copied into the VM as C:\sr.

.DESCRIPTION
    Unelevated, runs on the host from the repo. Uses the reference trees the
    harness extracted (install-base\firefox-<from>, install-base\firefox-<to>),
    so run the harness prepare once first:

        cargo run --release -- --from 156.0b5 --to 157.0b1 --prepare-only

    Writes to -Out (default work\sr-payload):
      trees\from\, trees\to\     the FROM / TO reference trees (the complete MARs' content)
      trees\damaged\             SR8's tree that does not start: -DamagedTree (default
                                 D7's snapshot work\d7-adaptive-iter1-DAMAGED\install,
                                 residue and file-status.txt left out), else FROM +
                                 install-base\firefox-152.0.6\firefox.exe (D7's content)
      trees\<name>.tree.txt      size TAB sha256 TAB path, per tree (Set-InstallTree.ps1,
                                 Collect-SrState.ps1)
      installers\Firefox Setup <from>.exe, ...<to>.exe   the full installers
                                 (ftp.mozilla.org; skip with -NoInstallerDownload)
      policies.json              updates, telemetry, default-browser checks and first-run
                                 pages off; restore_on_demand false and no close prompts
                                 as *default* prefs (not written to prefs.js)
      install.ini                full-installer options (install dir, no maintenance service)
      payload.ini                From, To, Port, Run, Urls (read by the VM scripts)
      harness\                   target\release\bug1681745-repro.exe + the FROM tree's
                                 vcruntime140*.dll (Collect-SrState.ps1 runs its
                                 --session-report in the VM); skip with -NoHarness
      the VM scripts (docs\sr-vm\*.ps1 but this one), payload.txt (sizes, sha256)

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File docs\sr-vm\Prepare-SrPayload.ps1
#>
[CmdletBinding()]
param(
    [string]$Repo = '',
    [string]$From = '156.0b5',
    [string]$To = '157.0b1',
    [string]$DamagedTree = '',
    [int]$Port = 62400,
    [string]$Run = 'vm-seed',
    [int]$Urls = 5,
    [string]$InstallDir = 'C:\Program Files\Mozilla Firefox',
    [string]$Out = '',
    [switch]$NoInstallerDownload,
    [switch]$NoHarness
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
if (-not $Repo) { $Repo = (Resolve-Path (Join-Path $here '..\..')).Path }
if (-not $Out) { $Out = Join-Path $Repo 'work\sr-payload' }
$Out = [IO.Path]::GetFullPath($Out)
$fromBase = Join-Path $Repo "install-base\firefox-$From"
$toBase = Join-Path $Repo "install-base\firefox-$To"
foreach ($b in $fromBase, $toBase) {
    if (-not (Test-Path -LiteralPath (Join-Path $b 'application.ini'))) { throw "missing $b; run: cargo run --release -- --from $From --to $To --prepare-only" }
}
if (-not $DamagedTree) { $DamagedTree = Join-Path $Repo 'work\d7-adaptive-iter1-DAMAGED\install' }
New-Item -ItemType Directory -Force -Path $Out | Out-Null

function Invoke-Robocopy([string]$src, [string]$dst, [string[]]$extra) {
    & robocopy.exe $src $dst /MIR /COPY:DT /DCOPY:T /R:1 /W:1 /XJ /NFL /NDL /NJH /NJS /NP @extra | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "robocopy $src -> $dst failed (exit $LASTEXITCODE)" }
}
function Write-TreeListing([string]$dir, [string]$file) {
    $root = $dir.TrimEnd('\')
    $lines = Get-ChildItem -LiteralPath $dir -Recurse -Force -File | Sort-Object FullName | ForEach-Object {
        "{0}`t{1}`t{2}" -f $_.Length, (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.FullName.Substring($root.Length).TrimStart('\')
    }
    [IO.File]::WriteAllText($file, (($lines -join "`r`n") + "`r`n"), [Text.Encoding]::UTF8)
    return @($lines).Count
}

$trees = Join-Path $Out 'trees'
New-Item -ItemType Directory -Force -Path $trees | Out-Null
Write-Host "trees: $fromBase, $toBase"
Invoke-Robocopy $fromBase (Join-Path $trees 'from') @()
Invoke-Robocopy $toBase (Join-Path $trees 'to') @()
$damagedNote = ''
if (Test-Path -LiteralPath (Join-Path $DamagedTree 'firefox.exe')) {
    Invoke-Robocopy $DamagedTree (Join-Path $trees 'damaged') @('/XF', 'file-status.txt', '*.moz-backup', '*.moz-draft', '*.moz-callback', '/XD', 'updating', 'tobedeleted', 'updated')
    $damagedNote = "damaged = $DamagedTree (residue and file-status.txt left out)"
} else {
    $exe152 = Join-Path $Repo 'install-base\firefox-152.0.6\firefox.exe'
    if (Test-Path -LiteralPath $exe152) {
        Invoke-Robocopy $fromBase (Join-Path $trees 'damaged') @()
        Copy-Item -LiteralPath $exe152 -Destination (Join-Path $trees 'damaged\firefox.exe') -Force
        $damagedNote = "damaged = FROM $From + $exe152 (D7's content; $DamagedTree not found)"
    } else {
        Write-Warning "no damaged tree: neither $DamagedTree nor $exe152 exists (SR8 needs one)"
        Remove-Item -LiteralPath (Join-Path $trees 'damaged') -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath (Join-Path $trees 'damaged.tree.txt') -Force -ErrorAction SilentlyContinue
    }
}
$counts = @{}
foreach ($t in 'from', 'to', 'damaged') {
    $d = Join-Path $trees $t
    if (Test-Path -LiteralPath $d) { $counts[$t] = Write-TreeListing $d (Join-Path $trees "$t.tree.txt") }
}
Write-Host "tree listings: $(($counts.Keys | Sort-Object | ForEach-Object { "$_ $($counts[$_]) files" }) -join ', ')"

# --- installers ------------------------------------------------------------------------
$inst = Join-Path $Out 'installers'
New-Item -ItemType Directory -Force -Path $inst | Out-Null
foreach ($v in $From, $To) {
    $file = Join-Path $inst "Firefox Setup $v.exe"
    if ($NoInstallerDownload -or (Test-Path -LiteralPath $file)) { continue }
    $url = "https://ftp.mozilla.org/pub/firefox/releases/$v/win64/en-US/Firefox%20Setup%20$v.exe"
    Write-Host "downloading $url"
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $url -OutFile "$file.part" -UseBasicParsing
    Move-Item -LiteralPath "$file.part" -Destination $file -Force
}

# --- policies, install.ini, payload.ini ----------------------------------------------------
$policies = @'
{
  "policies": {
    "DisableAppUpdate": true,
    "DisableTelemetry": true,
    "DisableDefaultBrowserAgent": true,
    "DontCheckDefaultBrowser": true,
    "OverrideFirstRunPage": "",
    "OverridePostUpdatePage": "",
    "SkipTermsOfUse": true,
    "UserMessaging": { "SkipOnboarding": true },
    "Preferences": {
      "browser.sessionstore.restore_on_demand": { "Value": false, "Status": "default" },
      "browser.tabs.warnOnClose": { "Value": false, "Status": "default" },
      "browser.warnOnQuit": { "Value": false, "Status": "default" },
      "browser.warnOnQuitShortcut": { "Value": false, "Status": "default" },
      "browser.startup.windowsLaunchOnLogin.enabled": { "Value": false, "Status": "default" },
      "datareporting.policy.dataSubmissionEnabled": { "Value": false, "Status": "locked" }
    }
  }
}
'@
[IO.File]::WriteAllText((Join-Path $Out 'policies.json'), $policies.Replace("`r`n", "`n").Replace("`n", "`r`n"), (New-Object Text.UTF8Encoding($false)))
$installIni = @"
[Install]
InstallDirectoryPath=$InstallDir
MaintenanceService=false
TaskbarShortcut=false
DesktopShortcut=true
StartMenuShortcut=true
PrivateBrowsingShortcut=false
RegisterDefaultAgent=false
OptionalExtensions=false
"@
[IO.File]::WriteAllText((Join-Path $Out 'install.ini'), $installIni.Replace("`r`n", "`n").Replace("`n", "`r`n"), [Text.Encoding]::ASCII)
$payloadIni = @"
[payload]
From=$From
To=$To
Port=$Port
Run=$Run
Urls=$Urls
InstallDir=$InstallDir
"@
[IO.File]::WriteAllText((Join-Path $Out 'payload.ini'), $payloadIni.Replace("`r`n", "`n").Replace("`n", "`r`n"), [Text.Encoding]::ASCII)

# --- scripts, harness -------------------------------------------------------------------------
Get-ChildItem -LiteralPath $here -Filter '*.ps1' | Where-Object { $_.Name -ne 'Prepare-SrPayload.ps1' } | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $Out $_.Name) -Force
}
if (-not $NoHarness) {
    $exe = Join-Path $Repo 'target\release\bug1681745-repro.exe'
    if (Test-Path -LiteralPath $exe) {
        $h = Join-Path $Out 'harness'
        New-Item -ItemType Directory -Force -Path $h | Out-Null
        Copy-Item -LiteralPath $exe -Destination $h -Force
        foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll') {
            $p = Join-Path $fromBase $dll
            if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination $h -Force }
        }
    } else { Write-Warning "no $exe (cargo build --release): the VM collector will not run --session-report" }
}

# --- payload.txt ----------------------------------------------------------------------------------
$lines = @(
    "SR1/SR8 payload, $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), repo $Repo (commit $((& git -C $Repo rev-parse --short HEAD 2>$null)))"
    "FROM $From  TO $To  marker port $Port  seed run '$Run' ($Urls URLs)  install dir $InstallDir"
    $damagedNote
    "trees: $(($counts.Keys | Sort-Object | ForEach-Object { "$_ $($counts[$_]) files" }) -join ', ') (listings in trees\*.tree.txt)"
    ''
)
Get-ChildItem -LiteralPath $Out -Recurse -File | Where-Object {
    $_.Name -ne 'payload.txt' -and $_.Name -notlike '*.part' -and -not $_.FullName.StartsWith((Join-Path $Out 'trees\'), [StringComparison]::OrdinalIgnoreCase)
} | Sort-Object FullName | ForEach-Object {
    $lines += '{0,12}  sha256 {1}  {2}' -f $_.Length, (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.FullName.Substring($Out.Length).TrimStart('\')
}
$total = (Get-ChildItem -LiteralPath $Out -Recurse -File | Measure-Object -Property Length -Sum).Sum
$lines += ''
$lines += ('total {0:N0} MB' -f ($total / 1MB))
[IO.File]::WriteAllText((Join-Path $Out 'payload.txt'), (($lines -join "`r`n") + "`r`n"), [Text.Encoding]::ASCII)
Write-Host "payload ready: $Out"
Get-Content -LiteralPath (Join-Path $Out 'payload.txt')

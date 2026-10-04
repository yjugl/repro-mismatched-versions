<#
.SYNOPSIS
    SR1 / SR8 VM scripts (SR1-prep): shared helpers,
    dot-sourced by the other scripts of docs\sr-vm\. Not run directly.

.DESCRIPTION
    Context (New-SrContext): the payload folder (the scripts' own folder,
    C:\sr in the VM), the output root (collect\, launches\, markers.log,
    session-seed.txt; the payload folder too, unless -DryRunRoot), the
    install directory and the Firefox profile root.

    Guard: every script that launches Firefox, or reads / writes the profile
    root, needs BUG1681745_VM=1 AND a virtual machine (Win32_ComputerSystem
    model), because a launch with no --profile does real profile selection:
    it writes %APPDATA%\Mozilla\Firefox\profiles.ini / installs.ini and uses
    the default profile. The only way to run them on
    the host is -DryRunRoot <dir under work\>: the profile root is then
    <dir>\fxroot (fake profiles.ini / installs.ini with one profile), every
    launch gets --new-instance --profile <that profile> and MOZ_NO_REMOTE=1,
    and "Create New Profile" stays refused (the SR-F1 guard: that click writes
    the real profiles.ini whatever --profile says).
#>

$SrVmEnv = 'BUG1681745_VM'
$SrSeedPrefix = '/bug1681745-repro/session/'
$SrCreateNewProfile = 'Create New Profile'

# --- guard and context ---------------------------------------------------------

function Get-SrVmStatus {
    $model = 'unknown'
    try {
        $cs = Get-CimInstance Win32_ComputerSystem -ErrorAction Stop
        $model = "$($cs.Manufacturer) $($cs.Model)".Trim()
    } catch {}
    [pscustomobject]@{
        EnvOk = ([Environment]::GetEnvironmentVariable($SrVmEnv) -eq '1')
        IsVm  = ($model -match 'Virtual Machine|VMware|VirtualBox|KVM|QEMU|Xen|Parallels')
        Model = $model
    }
}

function Assert-SrVm([string]$What) {
    $v = Get-SrVmStatus
    if (-not ($v.EnvOk -and $v.IsVm)) {
        throw ("$What uses the real Firefox profile root (%APPDATA%\Mozilla\Firefox: profiles.ini, installs.ini, the default profile) " +
            "and is refused unless $SrVmEnv=1 and this is a VM ($SrVmEnv=1: $($v.EnvOk); model '$($v.Model)'). " +
            'On the host, use -DryRunRoot <a directory under work\> instead.')
    }
}

function Read-SrPayloadIni([string]$Payload) {
    $ini = Read-SrIni (Join-Path $Payload 'payload.ini')
    if ($ini.Contains('payload')) { return $ini['payload'] }
    return [ordered]@{}
}

function New-SrContext {
    param(
        [string]$What,
        [string]$InstallDir = '',
        [string]$DryRunRoot = '',
        [string]$Root = '',
        [switch]$NoGuard
    )
    $payload = $PSScriptRoot
    $p = Read-SrPayloadIni $payload
    $port = 62400
    if ($p.Contains('Port')) { $port = [int]$p['Port'] }
    $ctx = [ordered]@{
        Payload     = $payload
        PayloadIni  = $p
        Port        = $port
        DryRun      = $false
        Root        = ''
        FirefoxRoot = ''
        InstallDir  = ''
        Desktop     = ''
    }
    if ($DryRunRoot) {
        $full = [IO.Path]::GetFullPath($DryRunRoot)
        if ($full -notmatch '\\work\\') { throw "-DryRunRoot must be a directory under a work\ directory (got $full)" }
        New-Item -ItemType Directory -Force -Path $full | Out-Null
        $ctx.DryRun = $true
        $ctx.Root = $full
        $ctx.FirefoxRoot = Join-Path $full 'fxroot'
        $ctx.Desktop = Join-Path $full 'Desktop'
        $ctx.InstallDir = if ($InstallDir) { [IO.Path]::GetFullPath($InstallDir) } else { Join-Path $full 'install' }
        Initialize-SrDryRunRoot $ctx.FirefoxRoot
    } else {
        if (-not $NoGuard) { Assert-SrVm $What }
        $ctx.Root = if ($Root) { [IO.Path]::GetFullPath($Root) } else { $payload }
        $ctx.FirefoxRoot = Join-Path $env:APPDATA 'Mozilla\Firefox'
        $ctx.Desktop = [Environment]::GetFolderPath('Desktop')
        $ctx.InstallDir = if ($InstallDir) { $InstallDir } else { 'C:\Program Files\Mozilla Firefox' }
    }
    return [pscustomobject]$ctx
}

# The dry run's fake profile root: one dedicated profile, as a first launch
# of an installed Firefox would leave, and the harness's side-effect prefs
# (updater.rs HARNESS_USER_JS) in its user.js (never a pref under test);
# not SR-O21's telemetry.fog.test.localhost_port: the install's policies.json
# DisableTelemetry already keeps Glean from recording and uploading.
function Initialize-SrDryRunRoot([string]$FxRoot) {
    $prof = Join-Path $FxRoot 'Profiles\dry.default-beta'
    if (Test-Path -LiteralPath (Join-Path $FxRoot 'installs.ini')) { return }
    New-Item -ItemType Directory -Force -Path $prof | Out-Null
    Set-Content -LiteralPath (Join-Path $FxRoot 'installs.ini') -Encoding ASCII -Value @(
        '[DRYRUN0000000000]', 'Default=Profiles/dry.default-beta', 'Locked=1', '')
    Set-Content -LiteralPath (Join-Path $FxRoot 'profiles.ini') -Encoding ASCII -Value @(
        '[InstallDRYRUN0000000000]', 'Default=Profiles/dry.default-beta', 'Locked=1', '',
        '[Profile0]', 'Name=default-beta', 'IsRelative=1', 'Path=Profiles/dry.default-beta', '',
        '[General]', 'StartWithLastProfile=1', 'Version=2', '')
    Set-Content -LiteralPath (Join-Path $prof 'user.js') -Encoding ASCII -Value @(
        '// Written by the SR1 VM scripts (dry run on the host) to prevent side effects.',
        'user_pref("app.update.background.enabled", false);',
        'user_pref("app.update.auto", false);',
        'user_pref("toolkit.winRegisterApplicationRestart", false);',
        'user_pref("browser.startup.windowsLaunchOnLogin.enabled", false);',
        'user_pref("default-browser-agent.enabled", false);',
        'user_pref("browser.shell.checkDefaultBrowser", false);',
        'user_pref("datareporting.policy.dataSubmissionEnabled", false);')
}

# --- INI files, profiles ---------------------------------------------------------

function Read-SrIni([string]$Path) {
    $ini = [ordered]@{}
    if (-not (Test-Path -LiteralPath $Path)) { return $ini }
    $sec = ''
    foreach ($line in Get-Content -LiteralPath $Path) {
        $t = $line.Trim()
        if ($t -match '^\[(.+)\]$') {
            $sec = $Matches[1]
            if (-not $ini.Contains($sec)) { $ini[$sec] = [ordered]@{} }
            continue
        }
        if ($sec -and $t -match '^([^=;#][^=]*)=(.*)$') { $ini[$sec][$Matches[1].Trim()] = $Matches[2].Trim() }
    }
    return $ini
}

function Resolve-SrProfilePath([string]$FxRoot, [string]$Path) {
    $p = $Path.Replace('/', '\')
    if ([IO.Path]::IsPathRooted($p)) { return $p }
    return (Join-Path $FxRoot $p)
}

function Get-SrText([string]$Path) {
    if (Test-Path -LiteralPath $Path) { return (Get-Content -LiteralPath $Path -Raw) }
    return "(absent: $Path)"
}

# Every profile the root knows: profiles.ini [Profile*] sections, plus
# directories under Profiles\ that no section lists. InstallDefaults = the
# installs.ini / profiles.ini [Install*] sections naming it as their Default.
function Get-SrProfiles($Ctx) {
    $fx = $Ctx.FirefoxRoot
    $pini = Read-SrIni (Join-Path $fx 'profiles.ini')
    $iini = Read-SrIni (Join-Path $fx 'installs.ini')
    $defaults = @{}
    foreach ($s in $iini.Keys) {
        if ($iini[$s].Contains('Default')) {
            $k = (Resolve-SrProfilePath $fx $iini[$s]['Default']).ToLowerInvariant()
            $defaults[$k] = @($defaults[$k]) + "installs.ini [$s] Locked=$($iini[$s]['Locked'])" | Where-Object { $_ }
        }
    }
    foreach ($s in $pini.Keys) {
        if ($s -like 'Install*' -and $pini[$s].Contains('Default')) {
            $k = (Resolve-SrProfilePath $fx $pini[$s]['Default']).ToLowerInvariant()
            $defaults[$k] = @($defaults[$k]) + "profiles.ini [$s] Locked=$($pini[$s]['Locked'])" | Where-Object { $_ }
        }
    }
    $list = New-Object System.Collections.Generic.List[object]
    $seen = @{}
    foreach ($s in $pini.Keys) {
        if ($s -notlike 'Profile*' -or -not $pini[$s].Contains('Path')) { continue }
        $dir = Resolve-SrProfilePath $fx $pini[$s]['Path']
        $seen[$dir.ToLowerInvariant()] = $true
        $list.Add([pscustomobject]@{
            Name = $pini[$s]['Name']; Dir = $dir; Section = $s; Listed = $true
            DefaultFlag = ($pini[$s]['Default'] -eq '1')
            InstallDefaults = @($defaults[$dir.ToLowerInvariant()] | Where-Object { $_ })
        })
    }
    $pdir = Join-Path $fx 'Profiles'
    if (Test-Path -LiteralPath $pdir) {
        foreach ($d in Get-ChildItem -LiteralPath $pdir -Directory -ErrorAction SilentlyContinue) {
            if ($seen.ContainsKey($d.FullName.ToLowerInvariant())) { continue }
            $list.Add([pscustomobject]@{
                Name = '(not in profiles.ini)'; Dir = $d.FullName; Section = ''; Listed = $false; DefaultFlag = $false
                InstallDefaults = @($defaults[$d.FullName.ToLowerInvariant()] | Where-Object { $_ })
            })
        }
    }
    return $list
}

# The profile a no-argument launch of the install would take: the Default of
# the only installs.ini section (else of the only profiles.ini [Install*]
# section, else the Default=1 profile). Throws when ambiguous.
function Get-SrInstallDefault($Ctx) {
    $fx = $Ctx.FirefoxRoot
    foreach ($pair in @(@('installs.ini', ''), @('profiles.ini', 'Install*'))) {
        $ini = Read-SrIni (Join-Path $fx $pair[0])
        $secs = @($ini.Keys | Where-Object { ($pair[1] -eq '' -or $_ -like $pair[1]) -and $ini[$_].Contains('Default') })
        if ($secs.Count -gt 1) { throw "$($pair[0]) has $($secs.Count) install sections ($($secs -join ', ')): more than one install; not the SR1 VM layout" }
        if ($secs.Count -eq 1) { return (Resolve-SrProfilePath $fx $ini[$secs[0]]['Default']) }
    }
    $d = Get-SrProfiles $Ctx | Where-Object { $_.DefaultFlag } | Select-Object -First 1
    if ($d) { return $d.Dir }
    return $null
}

function Test-SrProfileLocked([string]$Dir) {
    $lock = Join-Path $Dir 'parent.lock'
    if (-not (Test-Path -LiteralPath $lock)) { return $false }
    try { $fs = [IO.File]::Open($lock, 'Open', 'ReadWrite', 'None'); $fs.Close(); return $false } catch { return $true }
}

function Get-SrStamp([string]$Dir) {
    $f = Join-Path $Dir 'compatibility.ini'
    if (-not $Dir -or -not (Test-Path -LiteralPath $f)) { return [pscustomobject]@{ LastVersion = '(none)'; Time = $null } }
    $ini = Read-SrIni $f
    $v = if ($ini.Contains('Compatibility')) { $ini['Compatibility']['LastVersion'] } else { '(no [Compatibility])' }
    return [pscustomobject]@{ LastVersion = $v; Time = (Get-Item -LiteralPath $f).LastWriteTime }
}

$SrSessionFiles = @('sessionstore.jsonlz4', 'sessionstore-backups\recovery.jsonlz4', 'sessionstore-backups\recovery.baklz4',
    'sessionstore-backups\previous.jsonlz4', 'sessionCheckpoints.json', 'prefs.js', 'compatibility.ini')

# Session-relevant files of a profile: name, size, mtime (upgrade backups included).
function Get-SrSessionFiles([string]$Dir) {
    $out = New-Object System.Collections.Generic.List[object]
    if (-not $Dir -or -not (Test-Path -LiteralPath $Dir)) { return $out }
    $names = @($SrSessionFiles)
    $bk = Join-Path $Dir 'sessionstore-backups'
    if (Test-Path -LiteralPath $bk) {
        $names += @(Get-ChildItem -LiteralPath $bk -File -Filter 'upgrade.jsonlz4-*' -ErrorAction SilentlyContinue | ForEach-Object { "sessionstore-backups\$($_.Name)" })
    }
    foreach ($n in $names) {
        $f = Join-Path $Dir $n
        if (Test-Path -LiteralPath $f) {
            $i = Get-Item -LiteralPath $f
            $out.Add([pscustomobject]@{ Name = $n; Size = $i.Length; Time = $i.LastWriteTime })
        }
    }
    return $out
}

function Get-SrPref([string]$Dir, [string]$Name) {
    $f = Join-Path $Dir 'prefs.js'
    if (-not (Test-Path -LiteralPath $f)) { return $null }
    $q = [regex]::Escape($Name)
    $line = Get-Content -LiteralPath $f | Where-Object { $_ -match "^user_pref\(`"$q`",\s*(.*)\);\s*$" } | Select-Object -Last 1
    if ($line -and $line -match "^user_pref\(`"$q`",\s*(.*)\);\s*$") { return $Matches[1] }
    return $null
}

# Replace (or append) one user_pref line of prefs.js; Firefox must be closed.
function Set-SrPref([string]$Dir, [string]$Name, [string]$Value) {
    $f = Join-Path $Dir 'prefs.js'
    $q = [regex]::Escape($Name)
    $lines = @()
    if (Test-Path -LiteralPath $f) { $lines = @(Get-Content -LiteralPath $f | Where-Object { $_ -notmatch "^user_pref\(`"$q`"," }) }
    $lines += "user_pref(`"$Name`", $Value);"
    [IO.File]::WriteAllText($f, (($lines -join "`n") + "`n"), (New-Object System.Text.UTF8Encoding($false)))
}

function Get-SrAppIni([string]$InstallDir) {
    $a = Read-SrIni (Join-Path $InstallDir 'application.ini')
    $pl = Read-SrIni (Join-Path $InstallDir 'platform.ini')
    $app = if ($a.Contains('App')) { $a['App'] } else { @{} }
    $bld = if ($pl.Contains('Build')) { $pl['Build'] } else { @{} }
    [pscustomobject]@{
        Version = $app['Version']; BuildID = $app['BuildID']
        Milestone = $bld['Milestone']; PlatformBuildID = $bld['BuildID']
    }
}

function Get-SrMajor([string]$Version) {
    if ($Version -match '^(\d+)') { return [int]$Matches[1] }
    return -1
}

# --- processes and windows ---------------------------------------------------------

if (-not ('SrWin' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class SrWin {
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
    public class Win { public long Hwnd; public uint Pid; public string Class; public string Title; }
    public static List<Win> Top(uint[] pids) {
        HashSet<uint> set = new HashSet<uint>(pids);
        List<Win> list = new List<Win>();
        EnumWindows(delegate (IntPtr h, IntPtr l) {
            uint pid;
            GetWindowThreadProcessId(h, out pid);
            if (set.Contains(pid) && IsWindowVisible(h)) {
                StringBuilder c = new StringBuilder(256);
                GetClassNameW(h, c, 256);
                StringBuilder t = new StringBuilder(512);
                GetWindowTextW(h, t, 512);
                Win w = new Win();
                w.Hwnd = h.ToInt64(); w.Pid = pid; w.Class = c.ToString(); w.Title = t.ToString();
                list.Add(w);
            }
            return true;
        }, IntPtr.Zero);
        return list;
    }
    public static string Title(long h) {
        IntPtr p = new IntPtr(h);
        if (!IsWindow(p) || !IsWindowVisible(p)) return null;
        StringBuilder t = new StringBuilder(512);
        GetWindowTextW(p, t, 512);
        return t.ToString();
    }
    public static bool Close(long h) { return PostMessageW(new IntPtr(h), 0x0010, IntPtr.Zero, IntPtr.Zero); }
}
'@
}

# firefox.exe processes whose image is in the install directory (never an
# unrelated Firefox).
function Get-SrFirefox($Ctx) {
    $dir = $Ctx.InstallDir.TrimEnd('\') + '\'
    @(Get-Process -Name firefox -ErrorAction SilentlyContinue | Where-Object {
        $path = $null
        try { $path = $_.Path } catch {}
        $path -and $path.StartsWith($dir, [StringComparison]::OrdinalIgnoreCase)
    })
}

function Stop-SrFirefox($Ctx) {
    foreach ($p in Get-SrFirefox $Ctx) { try { $p.Kill() } catch {} }
    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-SrFirefox $Ctx).Count -gt 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 200 }
}

# Dry run only: the Run-key autostart entries and \Mozilla\ scheduled tasks a
# launch of the dry install may have registered (updater.rs
# cleanup_firefox_registrations).
function Clear-SrRegistrations($Ctx) {
    if (-not $Ctx.DryRun) { return }
    $dir = $Ctx.InstallDir.ToLowerInvariant()
    $run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $props = Get-ItemProperty -Path $run -ErrorAction SilentlyContinue
    if ($props) {
        foreach ($n in $props.PSObject.Properties.Name) {
            if ($n -like 'Mozilla-Firefox-*' -and "$($props.$n)".ToLowerInvariant().Contains($dir)) {
                Remove-ItemProperty -Path $run -Name $n -ErrorAction SilentlyContinue
            }
        }
    }
    try {
        Get-ScheduledTask -TaskPath '\Mozilla\' -ErrorAction Stop | Where-Object {
            ($_.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -join ' ' -like "*$dir*"
        } | ForEach-Object { Unregister-ScheduledTask -TaskName $_.TaskName -TaskPath $_.TaskPath -Confirm:$false -ErrorAction SilentlyContinue }
    } catch {}
}

# --- UI Automation (as src/uia.rs) -----------------------------------------------

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

function Get-SrUiaText([long]$Hwnd) {
    try {
        $e = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]$Hwnd)
        $names = New-Object System.Collections.Generic.List[string]
        foreach ($d in @($e) + @($e.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition))) {
            $n = "$($d.Current.Name)".Trim()
            if ($n -and -not $names.Contains($n)) { $names.Add($n) }
        }
        return ($names -join ' | ')
    } catch { return "(UI Automation failed: $($_.Exception.Message))" }
}

# The button names a -Click value matches (uia.rs ClickSpec). "Create New
# Profile" is refused unless this is the VM (even in a dry run).
function Resolve-SrClick([string]$Click) {
    $c = $Click.Trim()
    if (-not $c) { return @() }
    $names = switch -Regex ($c.ToLowerInvariant()) {
        '^(quit|exit|accept)$' { @('Exit', 'Quit') }
        '^(extra1|create|create new profile)$' { @($SrCreateNewProfile) }
        default { @($c) }
    }
    if ($names -contains $SrCreateNewProfile) {
        $v = Get-SrVmStatus
        if (-not ($v.EnvOk -and $v.IsVm)) {
            throw "a '$SrCreateNewProfile' click is refused here: it writes the real %APPDATA%\Mozilla\Firefox\profiles.ini / installs.ini, which --profile does not redirect (only in the SR1 VM with $SrVmEnv=1)"
        }
    }
    return $names
}

# Every Button under the window, retried until one named in $Names is there
# and enabled (or the timeout), then InvokePattern.Invoke() on it.
function Invoke-SrUiaButton([long]$Hwnd, [string[]]$Names, [int]$TimeoutMs = 20000) {
    $r = [pscustomobject]@{ Buttons = @(); Clicked = $null; Error = $null; TookMs = 0 }
    $t0 = Get-Date
    try {
        $e = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]$Hwnd)
        $cond = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Button)
        $deadline = $t0.AddMilliseconds($TimeoutMs)
        $hit = $null; $all = @()
        while ($true) {
            try { $all = @($e.FindAll([Windows.Automation.TreeScope]::Descendants, $cond)) } catch { $all = @() }
            $hit = $all | Where-Object { $n = "$($_.Current.Name)".Trim(); $n -and ($Names -contains $n) -and $_.Current.IsEnabled } | Select-Object -First 1
            if ($hit -or (Get-Date) -gt $deadline) { break }
            Start-Sleep -Milliseconds 300
        }
        $r.Buttons = @($all | ForEach-Object {
            $n = "$($_.Current.Name)".Trim()
            if ($n) { if ($_.Current.IsEnabled) { $n } else { "$n (disabled)" } }
        })
        if (-not $hit) {
            $r.Error = "no enabled button named $(($Names | ForEach-Object { "'$_'" }) -join ' / ') within $([int]($TimeoutMs / 1000)) s"
        } else {
            $r.Clicked = "$($hit.Current.Name)".Trim()
            $hit.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
        }
    } catch { $r.Error = "UI Automation: $($_.Exception.Message)" }
    $r.TookMs = [int]((Get-Date) - $t0).TotalMilliseconds
    return $r
}

# --- markers, seed --------------------------------------------------------------

# markers.log lines (Serve-Markers.ps1): time TAB method TAB path TAB pid TAB process
function Get-SrMarkerHits($Ctx, [datetime]$Since) {
    $log = Join-Path $Ctx.Root 'markers.log'
    $out = New-Object System.Collections.Generic.List[object]
    if (-not (Test-Path -LiteralPath $log)) { return $out }
    $fs = [IO.File]::Open($log, 'Open', 'Read', 'ReadWrite')
    try { $text = (New-Object IO.StreamReader($fs)).ReadToEnd() } finally { $fs.Close() }
    foreach ($line in $text -split "`r?`n") {
        $f = $line -split "`t"
        if ($f.Count -lt 3) { continue }
        $t = [datetime]::MinValue
        if (-not [datetime]::TryParseExact($f[0], 'yyyy-MM-dd HH:mm:ss.fff', $null, 'None', [ref]$t)) { continue }
        if ($t -lt $Since) { continue }
        $out.Add([pscustomobject]@{ Time = $t; Method = $f[1]; Path = $f[2]; Pid = $(if ($f.Count -gt 3) { $f[3] } else { '' }); Process = $(if ($f.Count -gt 4) { $f[4] } else { '' }) })
    }
    return $out
}

function Test-SrMarkerServer($Ctx) {
    $c = New-Object Net.Sockets.TcpClient
    try { $c.Connect('127.0.0.1', $Ctx.Port); return $true } catch { return $false } finally { $c.Close() }
}

# The seeded URLs of session-seed.txt (Seed-DefaultProfile.ps1), in the output root.
function Get-SrSeedUrls($Ctx) {
    $f = Join-Path $Ctx.Root 'session-seed.txt'
    if (-not (Test-Path -LiteralPath $f)) { return @() }
    return @(Get-Content -LiteralPath $f | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '^https?://[^/]+/bug1681745-repro/session/' } | Select-Object -Unique)
}

function Get-SrSeedPaths([object[]]$Hits) {
    return @($Hits | Where-Object { $_.Path.StartsWith($SrSeedPrefix) } | ForEach-Object { ($_.Path -split '[?#]')[0] } | Select-Object -Unique)
}

# --- records ----------------------------------------------------------------------

function Get-SrFreePath([string]$Dir, [string]$Name, [string]$Ext = '') {
    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    $p = Join-Path $Dir "$Name$Ext"
    $i = 2
    while (Test-Path -LiteralPath $p) { $p = Join-Path $Dir "$Name-$i$Ext"; $i++ }
    return $p
}

function Format-SrTime($t) { if ($t) { return $t.ToString('yyyy-MM-dd HH:mm:ss.fff') } else { return '-' } }

function Format-SrArgs([string[]]$A) {
    return (($A | ForEach-Object { if ($_ -match '[\s"]') { '"' + $_.Replace('"', '\"') + '"' } else { $_ } }) -join ' ')
}

# --- one Firefox launch -------------------------------------------------------------

<#
    Launch <install>\firefox.exe (no profile arguments in the VM: real profile
    selection), watch it until it ends, and write launches\<Label>.txt.

    Windows of the install's firefox.exe processes are recorded as they appear
    (class, title, UI Automation text for dialogs and message boxes). -Click
    NAME: invoke that button in the first dialog / message box / "Restore
    Session" browser window that has it. Without -Click (and unless -Exit
    leave) the downgrade dialog or a message box is recorded and closed with
    WM_CLOSE (the downgrade window: = its Exit), as the harness does; other
    dialogs are only recorded.

    -Exit clean: once a browser window is there, every expected marker is hit
    (or -Settle seconds), and the profile in use has written recovery.jsonlz4
    since the launch (or -Settle + 20 s), WM_CLOSE its browser windows 2 s
    later (SR-B2), kill 45 s after that (the harness's CLOSE_TIMEOUT; SR-O1:
    a Glean shutdown stall exits by itself at ~30.5 s). leave: the operator
    closes it (30 min cap). kill: kill after -Settle s. stamp: kill as soon as the watched
    profile's compatibility.ini changes (the D1 stray). write: kill at the
    watched profile's first recovery.jsonlz4 write (SR-D2 kill-after-write).
#>
function Invoke-SrLaunch {
    param(
        [Parameter(Mandatory = $true)] $Ctx,
        [string]$Label = 'launch',
        [string[]]$Arguments = @(),
        [switch]$Headless,
        [string]$Click = '',
        [ValidateSet('clean', 'leave', 'kill', 'stamp', 'write')] [string]$Exit = 'clean',
        [int]$Settle = 25,
        [int]$Timeout = 180,
        [int]$ExpectHits = -1,
        [string]$WatchProfile = ''
    )
    $clickNames = @(Resolve-SrClick $Click)
    $fx = Join-Path $Ctx.InstallDir 'firefox.exe'
    $recPath = Get-SrFreePath (Join-Path $Ctx.Root 'launches') $Label '.txt'
    $rec = New-Object System.Collections.Generic.List[string]
    $events = New-Object System.Collections.Generic.List[string]
    $app = Get-SrAppIni $Ctx.InstallDir
    $installDefault = Get-SrInstallDefault $Ctx
    if (-not $WatchProfile) { $WatchProfile = $installDefault }
    $expect = if ($ExpectHits -ge 0) { $ExpectHits } else { (Get-SrSeedUrls $Ctx).Count }
    $profilesBefore = @(Get-SrProfiles $Ctx)
    $stampsBefore = @{}
    foreach ($p in $profilesBefore) { $stampsBefore[$p.Dir.ToLowerInvariant()] = (Get-SrStamp $p.Dir).LastVersion }
    $iniBefore = @{
        profiles = Get-SrText (Join-Path $Ctx.FirefoxRoot 'profiles.ini')
        installs = Get-SrText (Join-Path $Ctx.FirefoxRoot 'installs.ini')
    }
    $watch0 = Get-SrStamp $WatchProfile

    $argv = @()
    if ($Ctx.DryRun) {
        # These act on the real profiles.ini whatever --profile says (a Refresh
        # adds its new profile there and moves the old one to the real Desktop).
        $bad = @($Arguments | Where-Object { $_ -match '^-{1,2}(reset-profile|migration|p|profilemanager|createprofile|profile)$' })
        if ($bad.Count) { throw "dry run: $($bad -join ' ') would use the real profile root; VM only" }
        if (-not $installDefault) { throw 'dry run: no profile in the fake installs.ini' }
        New-Item -ItemType Directory -Force -Path $installDefault | Out-Null
        $argv += @('--new-instance', '--profile', $installDefault)
    }
    if ($Headless) { $argv += '--headless' }
    $argv += $Arguments
    $cmdLine = "`"$fx`" $(Format-SrArgs $argv)".TrimEnd()

    $verdict = $null
    $ended = ''
    $clickRes = $null
    $clickWin = ''
    $clickAfter = ''
    $closeSent = $null
    $readyAt = $null
    $browserSeen = $false; $dialogSeen = $false; $msgboxSeen = $false
    $lockSeen = [ordered]@{}
    $seen = @{}
    $start = Get-Date

    if (-not (Test-Path -LiteralPath $fx)) {
        $verdict = 'NO-EXE'
        $ended = "no $fx"
    } elseif ((Get-SrFirefox $Ctx).Count -gt 0) {
        throw "a firefox.exe from $($Ctx.InstallDir) is already running: close it (or wait for it) first"
    } else {
        Write-Host "[$Label] $cmdLine"
        if ($Ctx.DryRun) { $env:MOZ_NO_REMOTE = '1' }
        try {
            if ($argv.Count -gt 0) {
                $proc = Start-Process -FilePath $fx -ArgumentList (Format-SrArgs $argv) -WorkingDirectory $Ctx.InstallDir -PassThru
            } else {
                $proc = Start-Process -FilePath $fx -WorkingDirectory $Ctx.InstallDir -PassThru
            }
        } finally { if ($Ctx.DryRun) { Remove-Item Env:MOZ_NO_REMOTE -ErrorAction SilentlyContinue } }
        $start = Get-Date
        $capSec = if ($Exit -eq 'leave') { 1800 } else { $Timeout }
        $deadline = $start.AddSeconds($capSec)
        $empty = 0
        $lastProfileScan = [datetime]::MinValue
        $profileDirs = @($profilesBefore | ForEach-Object { $_.Dir })

        :poll while ($true) {
            $now = Get-Date
            $ms = [int]($now - $start).TotalMilliseconds
            $procs = @(Get-SrFirefox $Ctx)
            if ($procs.Count -eq 0) {
                $empty++
                if ($empty -ge 3) { if (-not $ended) { $ended = 'every firefox.exe of the install exited' }; break poll }
            } else { $empty = 0 }

            # profiles in use (parent.lock held); new profiles appear after "Create New Profile"
            if (($now - $lastProfileScan).TotalSeconds -ge 2) {
                $profileDirs = @(Get-SrProfiles $Ctx | ForEach-Object { $_.Dir })
                $lastProfileScan = $now
            }
            foreach ($d in $profileDirs) {
                if (-not $lockSeen.Contains($d) -and (Test-SrProfileLocked $d)) {
                    $lockSeen[$d] = $ms
                    $events.Add(('{0,8} ms  profile in use (parent.lock held): {1}' -f $ms, $d))
                }
            }
            $inUse = if ($lockSeen.Count -gt 0) { @($lockSeen.Keys)[-1] } else { $WatchProfile }

            if ($procs.Count -gt 0) {
                $wins = [SrWin]::Top([uint32[]]@($procs | ForEach-Object { [uint32]$_.Id }))
                foreach ($w in $wins) {
                    $kind = switch ($w.Class) { 'MozillaDialogClass' { 'dialog' } '#32770' { 'message box' } 'MozillaWindowClass' { 'browser' } default { '' } }
                    if (-not $kind) { continue }
                    if (-not $seen.ContainsKey($w.Hwnd)) {
                        $text = ''
                        $seen[$w.Hwnd] = $true
                        if ($kind -ne 'browser') {
                            # Gecko fills a dialog after it appears; startup also
                            # shows short-lived untitled MozillaDialogClass windows.
                            Start-Sleep -Milliseconds 1500
                            if ($null -eq [SrWin]::Title($w.Hwnd)) {
                                $events.Add(('{0,8} ms  window {1} [{2}] pid {3} ''{4}'' gone within 1.5 s (transient, ignored)' -f $ms, $kind, $w.Class, $w.Pid, $w.Title))
                                continue
                            }
                            $text = Get-SrUiaText $w.Hwnd
                            if ($kind -eq 'dialog' -and "$($w.Title) $text" -match 'older version|newer version|Create New Profile') { $kind = 'downgrade dialog' }
                        }
                        $events.Add(('{0,8} ms  window {1} [{2}] pid {3}: ''{4}''{5}' -f $ms, $kind, $w.Class, $w.Pid, $w.Title, $(if ($text) { "`r`n              text: $text" } else { '' })))
                        Write-Host "[$Label] $kind '$($w.Title)' $text"
                        switch ($kind) { 'browser' { $browserSeen = $true } 'downgrade dialog' { $dialogSeen = $true } 'message box' { $msgboxSeen = $true } }
                        # Clicked or closed: the downgrade dialog and message boxes; any
                        # other dialog is only recorded.
                        if ($kind -eq 'downgrade dialog' -or $kind -eq 'message box') {
                            if ($clickNames.Count -gt 0 -and -not $clickRes) {
                                $clickRes = Invoke-SrUiaButton $w.Hwnd $clickNames 20000
                                $clickWin = "$kind '$($w.Title)'"
                                $clickAfter = Watch-SrWindowAfter $w.Hwnd $w.Title
                                $events.Add(('{0,8} ms  click {1}: {2}; buttons: {3}; after: {4}' -f [int]((Get-Date) - $start).TotalMilliseconds, ($clickNames -join '/'), $(if ($clickRes.Clicked) { "clicked '$($clickRes.Clicked)'" } else { "NOT clicked ($($clickRes.Error))" }), ($clickRes.Buttons -join ' | '), $clickAfter))
                                if (-not $clickRes.Clicked -and $Exit -ne 'leave') { [void][SrWin]::Close($w.Hwnd); $events.Add('              window closed by the script (WM_CLOSE) after the failed click') }
                            } elseif ($Exit -ne 'leave') {
                                [void][SrWin]::Close($w.Hwnd)
                                $events.Add(('{0,8} ms  {1} closed by the script (WM_CLOSE)' -f [int]((Get-Date) - $start).TotalMilliseconds, $kind))
                            }
                        }
                    }
                    if ($kind -eq 'browser' -and $clickNames.Count -gt 0 -and -not $clickRes -and $w.Title -like 'Restore Session*') {
                        $clickRes = Invoke-SrUiaButton $w.Hwnd $clickNames 20000
                        $clickWin = "browser '$($w.Title)'"
                        $clickAfter = Watch-SrWindowAfter $w.Hwnd $w.Title
                        $events.Add(('{0,8} ms  click {1} in about:sessionrestore: {2}; after: {3}' -f [int]((Get-Date) - $start).TotalMilliseconds, ($clickNames -join '/'), $(if ($clickRes.Clicked) { "clicked '$($clickRes.Clicked)'" } else { "NOT clicked ($($clickRes.Error))" }), $clickAfter))
                    }
                }
            }

            switch ($Exit) {
                'stamp' {
                    $s = Get-SrStamp $WatchProfile
                    if ($s.LastVersion -ne $watch0.LastVersion -or $s.Time -ne $watch0.Time) {
                        Stop-SrFirefox $Ctx
                        $ended = "killed at the stamp ($($watch0.LastVersion) -> $($s.LastVersion), written at +$([int]($s.Time - $start).TotalMilliseconds) ms, killed at +$([int]((Get-Date) - $start).TotalMilliseconds) ms)"
                        break poll
                    }
                }
                'write' {
                    $rf = Join-Path $WatchProfile 'sessionstore-backups\recovery.jsonlz4'
                    if ((Test-Path -LiteralPath $rf) -and (Get-Item -LiteralPath $rf).LastWriteTime -gt $start) {
                        $wt = (Get-Item -LiteralPath $rf).LastWriteTime
                        Stop-SrFirefox $Ctx
                        $ended = "killed after the first recovery.jsonlz4 write (+$([int]($wt - $start).TotalMilliseconds) ms, killed at +$([int]((Get-Date) - $start).TotalMilliseconds) ms)"
                        break poll
                    }
                }
                'kill' {
                    if (($now - $start).TotalSeconds -ge $Settle) { Stop-SrFirefox $Ctx; $ended = "killed after $Settle s"; break poll }
                }
                'clean' {
                    if (-not $closeSent -and $browserSeen) {
                        $hits = @(Get-SrSeedPaths @(Get-SrMarkerHits $Ctx $start)).Count
                        $el = ($now - $start).TotalSeconds
                        $settled = ($expect -gt 0 -and $hits -ge $expect) -or ($el -ge $Settle)
                        $rf = Join-Path $inUse 'sessionstore-backups\recovery.jsonlz4'
                        $wrote = (Test-Path -LiteralPath $rf) -and (Get-Item -LiteralPath $rf).LastWriteTime -gt $start
                        if ($settled -and ($wrote -or $el -ge $Settle + 20)) {
                            if (-not $readyAt) { $readyAt = $now }
                            elseif (($now - $readyAt).TotalSeconds -ge 2) {
                                foreach ($w in [SrWin]::Top([uint32[]]@($procs | ForEach-Object { [uint32]$_.Id })) | Where-Object { $_.Class -eq 'MozillaWindowClass' }) { [void][SrWin]::Close($w.Hwnd) }
                                $closeSent = Get-Date
                                $events.Add(('{0,8} ms  WM_CLOSE to the browser windows (hits {1}/{2}, recovery write since the launch: {3})' -f [int]($closeSent - $start).TotalMilliseconds, $hits, $expect, $wrote))
                            }
                        }
                    }
                    if ($closeSent -and ((Get-Date) - $closeSent).TotalSeconds -ge 45) {
                        Stop-SrFirefox $Ctx
                        $ended = 'killed 45 s after WM_CLOSE (clean exit did not finish)'
                        break poll
                    }
                }
            }
            if ((Get-Date) -gt $deadline) {
                Stop-SrFirefox $Ctx
                $ended = "killed at the $capSec s cap"
                break poll
            }
            Start-Sleep -Milliseconds 250
        }
        if ($closeSent -and $ended -eq 'every firefox.exe of the install exited') {
            $ended = "clean exit, $([int]((Get-Date) - $closeSent).TotalSeconds) s after WM_CLOSE"
        }
        Start-Sleep -Milliseconds 500
        Clear-SrRegistrations $Ctx
    }
    $end = Get-Date

    # --- verdict and record --------------------------------------------------------
    $hitsAll = @(Get-SrMarkerHits $Ctx $start | Where-Object { $_.Time -le $end.AddSeconds(1) })
    $seedHits = @(Get-SrSeedPaths $hitsAll)
    if (-not $verdict) {
        $clickNote = if ($clickRes) { if ($clickRes.Clicked) { " (clicked '$($clickRes.Clicked)')" } else { ' (click FAILED)' } } else { '' }
        if ($dialogSeen -and -not $browserSeen) { $verdict = "LOCKOUT$clickNote" }
        elseif ($dialogSeen) { $verdict = "LOCKOUT$clickNote, then a browser window" }
        elseif ($msgboxSeen -and -not $browserSeen) { $verdict = 'NO-START (message box)' }
        elseif ($browserSeen) {
            if ($expect -gt 0) {
                if ($seedHits.Count -ge $expect) { $verdict = "RESTORED $($seedHits.Count)/$expect" }
                elseif ($seedHits.Count -gt 0) { $verdict = "DEGRADED $($seedHits.Count)/$expect" }
                else { $verdict = "NOT-RESTORED 0/$expect" }
            } else { $verdict = 'STARTED (no seed expected)' }
            if ($clickRes) { $verdict += $clickNote }
        } elseif ($Headless) { $verdict = "HEADLESS ($($seedHits.Count) seed hit(s))" }
        else { $verdict = 'EXITED (no window)' }
    }
    $rec.Add("SR1 VM launch '$Label': $verdict")
    $rec.Add("  start $(Format-SrTime $start), end $(Format-SrTime $end) ($([int]($end - $start).TotalSeconds) s); ended: $ended")
    $rec.Add("  command: $cmdLine$(if ($Ctx.DryRun) { '   [dry run: MOZ_NO_REMOTE=1]' })")
    $rec.Add("  exit mode: $Exit, settle $Settle s, click: $(if ($clickNames.Count) { $clickNames -join ' / ' } else { '-' })")
    $rec.Add("  install: $($Ctx.InstallDir) (application.ini Version $($app.Version), BuildID $($app.BuildID))")
    $rec.Add("  install default profile before: $installDefault")
    $after = $null
    try { $after = Get-SrInstallDefault $Ctx } catch { $after = "(error: $($_.Exception.Message))" }
    $rec.Add("  install default profile after:  $after$(if ($after -ne $installDefault) { '   <== CHANGED' })")
    if ($clickRes) {
        $rec.Add("  click in $clickWin`: $(if ($clickRes.Clicked) { "clicked '$($clickRes.Clicked)' (InvokePattern, $($clickRes.TookMs) ms)" } else { "NOT clicked: $($clickRes.Error)" })")
        $rec.Add("    buttons found: $(if ($clickRes.Buttons.Count) { $clickRes.Buttons -join ' | ' } else { '(none)' })")
        $rec.Add("    after the click: $clickAfter")
    }
    $rec.Add("  marker hits during the launch: $($hitsAll.Count) request(s), seeded URLs hit $($seedHits.Count)/$expect")
    foreach ($h in $hitsAll) { $rec.Add("    $(Format-SrTime $h.Time)  $($h.Method) $($h.Path)  pid $($h.Pid) $($h.Process)") }
    $rec.Add('  events:')
    foreach ($e in $events) { $rec.Add("  $e") }
    $rec.Add('  profiles (stamp before -> after; in use; session files written during the launch):')
    foreach ($p in @(Get-SrProfiles $Ctx)) {
        $k = $p.Dir.ToLowerInvariant()
        $b = if ($stampsBefore.ContainsKey($k)) { $stampsBefore[$k] } else { '(new profile)' }
        $a = (Get-SrStamp $p.Dir).LastVersion
        $use = if ($lockSeen.Contains($p.Dir)) { "IN USE from +$($lockSeen[$p.Dir]) ms" } else { 'not used' }
        $rec.Add("    $($p.Dir)  [$($p.Name)$(if ($p.InstallDefaults.Count) { '; install default' })]  stamp $b -> $a; $use")
        $written = @(Get-SrSessionFiles $p.Dir | Where-Object { $_.Time -ge $start })
        foreach ($f in $written) { $rec.Add("        wrote $($f.Name) ($($f.Size) B, $(Format-SrTime $f.Time))") }
    }
    $iniAfter = @{
        profiles = Get-SrText (Join-Path $Ctx.FirefoxRoot 'profiles.ini')
        installs = Get-SrText (Join-Path $Ctx.FirefoxRoot 'installs.ini')
    }
    foreach ($n in 'installs', 'profiles') {
        if ($iniAfter[$n] -eq $iniBefore[$n]) {
            $rec.Add("  $n.ini: unchanged")
            $rec.Add(($iniAfter[$n] -split "`r?`n" | Where-Object { $_ } | ForEach-Object { "      $_" }) -join "`r`n")
        } else {
            $rec.Add("  $n.ini: CHANGED; before:")
            $rec.Add(($iniBefore[$n] -split "`r?`n" | Where-Object { $_ } | ForEach-Object { "      $_" }) -join "`r`n")
            $rec.Add('    after:')
            $rec.Add(($iniAfter[$n] -split "`r?`n" | Where-Object { $_ } | ForEach-Object { "      $_" }) -join "`r`n")
        }
    }
    Set-Content -LiteralPath $recPath -Value $rec -Encoding UTF8
    Write-Host ($rec[0..([Math]::Min(8, $rec.Count - 1))] -join "`r`n")
    Write-Host "[$Label] record: $recPath"
    return [pscustomobject]@{
        Verdict = $verdict; Ended = $ended; Start = $start; End = $end; Record = $recPath
        SeedHits = $seedHits.Count; Expect = $expect; Click = $clickRes; ProfilesInUse = @($lockSeen.Keys)
        Watch0 = $watch0; Watch1 = (Get-SrStamp $WatchProfile); WatchProfile = $WatchProfile
        CloseSent = $closeSent
    }
}

function Watch-SrWindowAfter([long]$Hwnd, [string]$Before) {
    $deadline = (Get-Date).AddSeconds(5)
    while ($true) {
        $t = [SrWin]::Title($Hwnd)
        if ($null -eq $t) { return 'window closed' }
        if ($t -ne $Before) { return "window title -> '$t'" }
        if ((Get-Date) -gt $deadline) { return "window unchanged after 5 s ('$Before')" }
        Start-Sleep -Milliseconds 100
    }
}

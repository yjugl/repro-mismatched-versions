<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, unelevated (as
    the Firefox user): snapshot one step into collect\<Step>\, in a layout
    the harness's --session-report reads directly.

.DESCRIPTION
    collect\<Step>\
      state.txt           summary: install (which payload tree it matches,
                          application.ini, policies.json), every profile (name,
                          profiles.ini Default, install default + Locked, in use,
                          stamp and AHEAD / NOT-AHEAD against the install,
                          browser.startup.page, resume_session_once, session
                          files), the downgrade pings, the marker hits so far
      ini\                profiles.ini, installs.ini
      profiles\<dir>\     each profile of the root: compatibility.ini, prefs.js,
                          user.js, times.json, sessionstore.jsonlz4,
                          sessionstore-backups\*, sessionCheckpoints.json,
                          Invalidprefs.js, files.txt (every file: size, mtime)
      old-firefox-data\<dir>\  the same for Desktop\Old Firefox Data\* (Refresh)
      pings\, pings.txt   %APPDATA%\Mozilla\Firefox\Pending Pings\* and the
                          downgrade ping's payload (button 0 = Exit / Quit,
                          1 = Create New Profile)
      install-listing.txt every install file: size, mtime, sha256
      markers.log, launches\, tree-log.txt, install-log.txt, session-seed.txt
                          copies (the seed file at the step root, where
                          --session-report looks for the expected URLs)
      session-report.txt  harness\bug1681745-repro.exe --session-report <step>
                          (when the payload has the harness)
      note.txt            -Note (what you saw)

    Refused unless BUG1681745_VM=1 in a VM; -DryRunRoot <dir under work\> is
    the host dry run (its fake profile root and Desktop).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Collect-SrState.ps1 -Step SR1-03-created -Note "dialog shown, Create New Profile clicked, empty window"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)] [string]$Step,
    [string]$Note = '',
    [string]$InstallDir = '',
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    $ctx = New-SrContext -What 'Collect-SrState.ps1' -InstallDir $InstallDir -DryRunRoot $DryRunRoot
    $dest = Get-SrFreePath (Join-Path $ctx.Root 'collect') $Step
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    $state = New-Object System.Collections.Generic.List[string]
    $state.Add("SR1 VM collect '$Step' at $(Format-SrTime (Get-Date)) by $env:USERNAME on $env:COMPUTERNAME$(if ($ctx.DryRun) { ' [dry run]' })")
    if ($Note) { Set-Content -LiteralPath (Join-Path $dest 'note.txt') -Value $Note -Encoding UTF8; $state.Add("note: $Note") }
    $running = @(Get-SrFirefox $ctx)
    $state.Add("firefox.exe of the install running: $($running.Count)$(if ($running.Count) { ' (pids ' + (($running | ForEach-Object { $_.Id }) -join ', ') + ')' })")

    # --- install -----------------------------------------------------------------
    $state.Add(''); $state.Add("== install $($ctx.InstallDir) ==")
    $inst = $ctx.InstallDir
    $hashes = @{}
    $lines = @()
    if (Test-Path -LiteralPath $inst) {
        foreach ($f in Get-ChildItem -LiteralPath $inst -Recurse -Force -File -ErrorAction SilentlyContinue | Sort-Object FullName) {
            $rel = $f.FullName.Substring($inst.TrimEnd('\').Length).TrimStart('\')
            $h = try { (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256 -ErrorAction Stop).Hash.ToLowerInvariant() } catch { 'unreadable' }
            $hashes[$rel.ToLowerInvariant()] = $h
            $lines += '{0,12}  {1}  {2}  {3}' -f $f.Length, (Format-SrTime $f.LastWriteTime), $h, $rel
        }
    } else { $lines += "(missing: $inst)" }
    Set-Content -LiteralPath (Join-Path $dest 'install-listing.txt') -Value $lines -Encoding UTF8
    $app = Get-SrAppIni $inst
    $state.Add("application.ini Version $($app.Version) BuildID $($app.BuildID); platform.ini Milestone $($app.Milestone)")
    foreach ($n in 'firefox.exe', 'xul.dll') {
        $p = Join-Path $inst $n
        $state.Add("$n`: $(if (Test-Path -LiteralPath $p) { 'FileVersion ' + (Get-Item -LiteralPath $p).VersionInfo.FileVersion } else { 'MISSING' })")
    }
    $state.Add("distribution\policies.json: $(Test-Path -LiteralPath (Join-Path $inst 'distribution\policies.json'))")
    $best = $null
    foreach ($t in Get-ChildItem -LiteralPath (Join-Path $ctx.Payload 'trees') -Filter '*.tree.txt' -ErrorAction SilentlyContinue) {
        $name = $t.Name -replace '\.tree\.txt$', ''
        $same = 0; $diff = 0; $miss = 0
        foreach ($l in Get-Content -LiteralPath $t.FullName) {
            $f = $l -split "`t"
            if ($f.Count -lt 3) { continue }
            $k = $f[2].ToLowerInvariant()
            if (-not $hashes.ContainsKey($k)) { $miss++ } elseif ($hashes[$k] -eq $f[1]) { $same++ } else { $diff++ }
        }
        $state.Add("  vs payload tree '$name': $same same, $diff differ, $miss missing")
        if ($diff -eq 0 -and $miss -eq 0) { $best = $name }
    }
    $state.Add("install = $(if ($best) { "the '$best' tree (every file of it identical)" } else { 'no payload tree exactly (see the counts)' })")

    # --- profile root ----------------------------------------------------------------
    $fx = $ctx.FirefoxRoot
    $state.Add(''); $state.Add("== profile root $fx ==")
    $iniDir = Join-Path $dest 'ini'
    New-Item -ItemType Directory -Force -Path $iniDir | Out-Null
    foreach ($n in 'profiles.ini', 'installs.ini') {
        $p = Join-Path $fx $n
        if (Test-Path -LiteralPath $p) {
            Copy-Item -LiteralPath $p -Destination $iniDir
            $state.Add("-- $n --")
            foreach ($l in Get-Content -LiteralPath $p) { if ($l.Trim()) { $state.Add("   $l") } }
        } else { $state.Add("-- ${n}: absent --") }
    }
    $installDefault = $null
    try { $installDefault = Get-SrInstallDefault $ctx } catch { $state.Add("install default: $($_.Exception.Message)") }
    $state.Add("profile a no-argument launch takes (install default): $installDefault")

    $keep = @('compatibility.ini', 'prefs.js', 'user.js', 'times.json', 'sessionstore.jsonlz4', 'sessionCheckpoints.json', 'Invalidprefs.js')
    function Save-Profile([string]$dir, [string]$to) {
        New-Item -ItemType Directory -Force -Path $to | Out-Null
        foreach ($k in $keep) { $p = Join-Path $dir $k; if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination $to -ErrorAction SilentlyContinue } }
        $bk = Join-Path $dir 'sessionstore-backups'
        if (Test-Path -LiteralPath $bk) {
            New-Item -ItemType Directory -Force -Path (Join-Path $to 'sessionstore-backups') | Out-Null
            Get-ChildItem -LiteralPath $bk -File | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $to 'sessionstore-backups') -ErrorAction SilentlyContinue }
        }
        $fl = @(Get-ChildItem -LiteralPath $dir -Recurse -Force -File -ErrorAction SilentlyContinue | Sort-Object FullName | ForEach-Object {
            '{0,12}  {1}  {2}' -f $_.Length, (Format-SrTime $_.LastWriteTime), $_.FullName.Substring($dir.TrimEnd('\').Length).TrimStart('\') })
        Set-Content -LiteralPath (Join-Path $to 'files.txt') -Value $fl -Encoding UTF8
    }
    function Describe-Profile([string]$dir, [string]$title) {
        $s = Get-SrStamp $dir
        $major = Get-SrMajor $s.LastVersion
        $instMajor = Get-SrMajor $app.Version
        $ahead = if ($major -lt 0) { 'NO-STAMP' } elseif ($major -gt $instMajor) { "AHEAD ($major > installed $instMajor)" } else { 'NOT-AHEAD' }
        $state.Add("$title")
        $state.Add("    dir $dir; in use (parent.lock held): $(Test-SrProfileLocked $dir)")
        $state.Add("    compatibility.ini LastVersion $($s.LastVersion) ($(Format-SrTime $s.Time)): $ahead")
        $state.Add("    prefs.js browser.startup.page = $(Get-SrPref $dir 'browser.startup.page'); resume_session_once = $(Get-SrPref $dir 'browser.sessionstore.resume_session_once'); toolkit.telemetry.server = $(Get-SrPref $dir 'toolkit.telemetry.server')")
        $files = @(Get-SrSessionFiles $dir | Where-Object { $_.Name -notin 'prefs.js', 'compatibility.ini' })
        if ($files.Count) { foreach ($f in $files) { $state.Add("    $($f.Name)  $($f.Size) B  $(Format-SrTime $f.Time)") } } else { $state.Add('    no session file') }
    }
    $pdest = Join-Path $dest 'profiles'
    foreach ($p in Get-SrProfiles $ctx) {
        $flags = @()
        if ($p.DefaultFlag) { $flags += 'profiles.ini Default=1' }
        $flags += $p.InstallDefaults
        if ($installDefault -and $p.Dir -eq $installDefault) { $flags += 'INSTALL DEFAULT' }
        if (-not (Test-Path -LiteralPath $p.Dir)) { $state.Add("profile [$($p.Section)] $($p.Name): directory MISSING ($($p.Dir))"); continue }
        Describe-Profile $p.Dir "profile [$($p.Section)] Name=$($p.Name)$(if ($flags.Count) { '  {' + ($flags -join '; ') + '}' })"
        Save-Profile $p.Dir (Join-Path $pdest (Split-Path $p.Dir -Leaf))
    }
    $old = Join-Path $ctx.Desktop 'Old Firefox Data'
    if (Test-Path -LiteralPath $old) {
        $state.Add(''); $state.Add("== $old (Refresh) ==")
        foreach ($d in Get-ChildItem -LiteralPath $old -Directory) {
            Describe-Profile $d.FullName "old profile $($d.Name)"
            Save-Profile $d.FullName (Join-Path (Join-Path $dest 'old-firefox-data') $d.Name)
        }
    }

    # --- downgrade pings ------------------------------------------------------------------
    $state.Add(''); $state.Add('== Pending Pings ==')
    $pp = Join-Path $fx 'Pending Pings'
    $pl = @()
    if (Test-Path -LiteralPath $pp) {
        $pd = Join-Path $dest 'pings'
        New-Item -ItemType Directory -Force -Path $pd | Out-Null
        foreach ($f in Get-ChildItem -LiteralPath $pp -File | Sort-Object LastWriteTime) {
            Copy-Item -LiteralPath $f.FullName -Destination $pd
            try {
                $j = Get-Content -LiteralPath $f.FullName -Raw | ConvertFrom-Json
                $line = "$($f.Name) $(Format-SrTime $f.LastWriteTime): type $($j.type), created $($j.creationDate)"
                if ($j.type -eq 'downgrade') {
                    $b = $j.payload.button
                    $line += ", app $($j.application.version) ($($j.application.buildId)), lastVersion $($j.payload.lastVersion) ($($j.payload.lastBuildId)), hasSync $($j.payload.hasSync), button $b = $(switch ($b) { 0 { 'Exit / Quit' } 1 { 'Create New Profile' } default { '?' } })"
                }
            } catch { $line = "$($f.Name): not JSON ($($_.Exception.Message))" }
            $pl += $line
        }
    }
    if (-not $pl.Count) { $pl += '(no pending ping)' }
    Set-Content -LiteralPath (Join-Path $dest 'pings.txt') -Value $pl -Encoding UTF8
    foreach ($l in $pl) { $state.Add("  $l") }

    # --- markers, records -------------------------------------------------------------------
    foreach ($n in 'markers.log', 'session-seed.txt', 'tree-log.txt', 'install-log.txt') {
        $p = Join-Path $ctx.Root $n
        if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination $dest }
    }
    $ld = Join-Path $ctx.Root 'launches'
    if (Test-Path -LiteralPath $ld) { Copy-Item -LiteralPath $ld -Destination $dest -Recurse }
    $hits = @(Get-SrMarkerHits $ctx ([datetime]::MinValue))
    $state.Add(''); $state.Add("== markers.log: $($hits.Count) request(s) ==")
    $seedReq = @($hits | Where-Object { $_.Path.StartsWith($SrSeedPrefix) })
    foreach ($g in $seedReq | Group-Object { ($_.Path -split '[?#]')[0] } | Sort-Object Name) { $state.Add("  $($g.Name): $($g.Count) hit(s), last $(Format-SrTime ($g.Group | Select-Object -Last 1).Time)") }
    $state.Add("  other requests: $($hits.Count - $seedReq.Count)")
    $state.Add(''); $state.Add('== launches ==')
    if (Test-Path -LiteralPath $ld) {
        foreach ($f in Get-ChildItem -LiteralPath $ld -Filter '*.txt' | Sort-Object LastWriteTime) { $state.Add("  $($f.BaseName): $((Get-Content -LiteralPath $f.FullName -TotalCount 1) -replace '^SR1 VM launch ', '')") }
    }

    # --- harness session report ---------------------------------------------------------------
    $exe = Join-Path $ctx.Payload 'harness\bug1681745-repro.exe'
    if (Test-Path -LiteralPath $exe) {
        $prevEap = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $out = @(& $exe --session-report $dest 2>&1 | ForEach-Object { "$_" })
        $ErrorActionPreference = $prevEap
        Set-Content -LiteralPath (Join-Path $dest 'session-report.txt') -Value $out -Encoding UTF8
        $state.Add(''); $state.Add("== session-report.txt ($($out.Count) lines; seed verdicts) ==")
        foreach ($l in $out | Where-Object { $_ -match '^\S|^\s+seed:' }) { $state.Add("  $l") }
    }
    Set-Content -LiteralPath (Join-Path $dest 'state.txt') -Value $state -Encoding UTF8
    Write-Host ($state -join "`r`n")
    Write-Host "collected '$Step' -> $dest"
    exit 0
} catch {
    Write-Host "Collect-SrState.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

<#
.SYNOPSIS
    S3 (I4), in the VM, elevated: attach cdb to every new updater.exe and
    stop the one that applies the update at a chosen backup_discard delete
    (K1 = xul.dll.moz-backup, K2 = firefox.exe.moz-backup).

.DESCRIPTION
    The service's updater runs as SYSTEM from
    "C:\Program Files (x86)\Mozilla Maintenance Service\update\updater.exe"
    (workmonitor.cpp copies install\updater.exe there), so this must run
    elevated (cdb enables SeDebugPrivilege itself).

    Polls for new updater.exe processes every -PollMs, logs each one (PID,
    parent, image path, command line) to <Out>\watch.log, and attaches
    "cdb -p <pid>" in its own console window (log: <Out>\cdb-<pid>.log) with a
    breakpoint on KERNELBASE!DeleteFileW. The updater's backup_discard() ->
    ensure_remove() -> _wremove() -> DeleteFileW() (updater.cpp, 156.0.1 and
    157.0), so a DeleteFileW whose path ends with "<File>.moz-backup" is the
    instant before that backup is deleted in Finish(OK): FINISH <File> has
    been logged and no later FINISH has run (the G7 kill point). Every other
    DeleteFileW continues at once ("gc"). The breakpoint uses KERNELBASE's
    export and cdb runs with an empty symbol path (-y <Out>\nosym), so arming
    it downloads nothing and the stack in the cdb log is export-relative
    (updater+0x...). At the hit a full dump <Out>\updater-hit_*.dmp is written
    (unless -NoDump), to be symbolized later on the host (Mozilla symbol
    server) if the stack matters.

    Attaching to the unelevated updater too is harmless: it never deletes a
    .moz-backup (only the instance that applies the update does).

    -Action
      Kill          at the hit: stack and dump, then "q", which
                    terminates the updater (exit code 0xC0000354, i.e. nonzero:
                    the service then writes "failed: 30" =
                    SERVICE_STILL_APPLYING_ON_FAILURE). After -MaxHits hits the
                    watcher stops attaching and only logs processes, so a later
                    updater (the UAC retry, a complete fallback) runs unhindered.
                    With -CollectOnHit the watcher then runs Collect-S3State.ps1
                    (step "<CollectStep>") once the updater is gone.
      Hold          at the hit: stack, then stay broken in (the updater is
                    frozen before the delete). For the power-loss variant: turn
                    the VM off from the host now (Stop-VM -TurnOff). The
                    unelevated updater gives up waiting for the service after
                    10 minutes, so do it well before that.
      KillOnAttach  terminate each matching updater (failed staging, variant
                    V2: -Only Service -Mode Staging): for a service updater
                    once its secure UpdateLogs\<hash>.status says "applying"
                    (at most 15 s), otherwise after -KillDelayMs; then cdb
                    attaches and quits (exit 0xC0000354).
      Observe       do not attach; only log updater processes and their exits.
    -Only Any|Service|User   which updaters to act on (Service = the copy in
                    the Maintenance Service's update\ directory).
    -Mode Any|Staging|NonStaging   Staging = the pid argument is -1.
    -PathFilter REGEX   only updaters whose image path matches (local tests).

.EXAMPLE
    # K1, main run:
    powershell -ExecutionPolicy Bypass -File C:\s3\Watch-Updater.ps1 -Action Kill -File xul.dll -CollectOnHit -CollectStep main-02-killed -User s3user
.EXAMPLE
    # power loss at K1:
    powershell -ExecutionPolicy Bypass -File C:\s3\Watch-Updater.ps1 -Action Hold -File xul.dll
.EXAMPLE
    # failed staging (kill the service's staging updater):
    powershell -ExecutionPolicy Bypass -File C:\s3\Watch-Updater.ps1 -Action KillOnAttach -Only Service -Mode Staging
#>
[CmdletBinding()]
param(
    [ValidateSet('Kill', 'Hold', 'KillOnAttach', 'Observe')]
    [string]$Action = 'Kill',
    [string]$File = 'xul.dll',
    [ValidateSet('Any', 'Service', 'User')]
    [string]$Only = 'Any',
    [ValidateSet('Any', 'Staging', 'NonStaging')]
    [string]$Mode = 'Any',
    [string]$PathFilter = '',
    [string]$Out = '',
    [string]$Cdb = '',
    [switch]$NoDump,
    [int]$MaxHits = 1,
    [int]$KillDelayMs = 1500,
    [int]$PollMs = 20,
    [switch]$CollectOnHit,
    [string]$CollectStep = 'killed',
    [string]$User = '',
    [switch]$AllowUnelevated
)

$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Definition
if (-not $Out) { $Out = Join-Path $here ('watch-' + (Get-Date -Format 'yyyyMMdd-HHmmss')) }
if ($Out -match '\s') { throw "-Out must not contain spaces (cdb script paths): $Out" }
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$log = Join-Path $Out 'watch.log'

function Write-WatchLog([string]$msg) {
    $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss.fff'), $msg
    Write-Host $line
    Add-Content -Path $log -Value $line -Encoding ASCII
}

$id = [Security.Principal.WindowsIdentity]::GetCurrent()
$elevated = (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $elevated -and -not $AllowUnelevated) {
    throw 'run this elevated (the service updater runs as SYSTEM); -AllowUnelevated is for local tests on your own processes'
}

if (-not $Cdb) {
    $Cdb = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers\x64\cdb.exe'),
        (Join-Path $env:ProgramFiles 'Windows Kits\10\Debuggers\x64\cdb.exe')
    ) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
}
if ($Action -ne 'Observe' -and (-not $Cdb -or -not (Test-Path -LiteralPath $Cdb))) {
    throw 'cdb.exe not found; install "Debugging Tools for Windows" or pass -Cdb'
}

$pattern = '*' + $File + '.moz-backup'
Write-WatchLog "watcher: action=$Action file=$File (pattern $pattern) only=$Only mode=$Mode filter='$PathFilter' maxHits=$MaxHits elevated=$elevated cdb=$Cdb out=$Out"

# The breakpoint body, run on every DeleteFileW (x64: rcx = lpFileName).
# "$$><" condenses the file into one command line; the alias is re-expanded
# inside .block (the documented pattern for alias-based conditions). A match
# records the hit in $t0 and stays broken in, which returns control to the
# start script after its "g"; everything else continues at once ("gc").
# ("q" is rejected inside a breakpoint command, and "g" after ".kill" does not
# resume there, so the kill is done by the start script: tested 2026-09-26.)
$hitCommands = @(
    'r $t0 = 1',
    '.echo S3-HIT DeleteFileW(${s3del})',
    '.echotime',
    'du @rcx',
    '|.',
    'k 30'
)
if (-not $NoDump) { $hitCommands += ".dump /ma /u $Out\updater-hit.dmp" }
$bpScript = Join-Path $Out 'bp-delete.cdb'
$bpLines = @(
    'as /mu ${/v:s3del} @rcx'
    '.block'
    '{'
    "  .if (`$spat(@`"`${s3del}`", `"$pattern`"))"
    '  {'
) + ($hitCommands | ForEach-Object { '    ' + $_ }) + @(
    '  }'
    '  .else'
    '  {'
    '    gc'
    '  }'
    '}'
)
[System.IO.File]::WriteAllText($bpScript, (($bpLines -join "`r`n") + "`r`n"), [System.Text.Encoding]::ASCII)

function New-StartScript([int]$procId) {
    $p = Join-Path $Out "cdb-start-$procId.cdb"
    $lines = @('.echo S3WATCH attached', '.echotime', '|.')
    if ($Action -eq 'KillOnAttach') {
        $lines += @('.echo S3-KILL on attach', 'q')
    } else {
        $lines += @(
            'r $t0 = 0',
            'sxn ld',
            'sxd av',
            'sxd sov',
            # backslashes are escapes inside a quoted bp command string
            "bp KERNELBASE!DeleteFileW `"`$`$>< $($bpScript.Replace('\', '\\'))`"",
            'bl',
            'g',
            # Back here at the hit, or at any other break (process exit, a
            # failed breakpoint script): only a real hit ($t0 = 1) is killed or
            # held, anything else is detached (qd) and runs on.
            '.echotime'
        )
        if ($Action -eq 'Kill') {
            $lines += '.if (@$t0 == 1) { .echo S3-KILL terminating the updater now; q } .else { .echo S3-NOHIT detaching; qd }'
        } else {
            $lines += '.if (@$t0 == 1) { .echo S3-HOLD updater frozen before the delete, turn the VM off from the host NOW with Stop-VM -TurnOff } .else { .echo S3-NOHIT detaching; qd }'
        }
    }
    [System.IO.File]::WriteAllText($p, (($lines -join "`r`n") + "`r`n"), [System.Text.Encoding]::ASCII)
    return $p
}

# cdb would append an inherited _NT_SYMBOL_PATH to -y and could then try a
# symbol server while arming the breakpoint.
$env:_NT_SYMBOL_PATH = ''
$env:_NT_ALT_SYMBOL_PATH = ''

$serviceDir = (Join-Path ${env:ProgramFiles(x86)} 'Mozilla Maintenance Service\update').ToLowerInvariant()
$known = @{}
$hits = 0
$hitPending = $null
$collectScript = Join-Path $here 'Collect-S3State.ps1'

try {
    while ($true) {
        $procs = @(Get-Process -Name updater -ErrorAction SilentlyContinue)
        foreach ($pr in $procs) {
            if ($known.ContainsKey($pr.Id)) { continue }
            $info = @{ attached = $false; cdb = $null; log = $null; proc = $pr; path = ''; cmd = '' }
            $known[$pr.Id] = $info
            try { [void]$pr.Handle } catch {}   # keep a handle so the exit code stays readable
            $cim = Get-CimInstance Win32_Process -Filter "ProcessId=$($pr.Id)" -ErrorAction SilentlyContinue
            $path = ''; $cmd = ''; $ppid = ''
            if ($cim) { $path = "$($cim.ExecutablePath)"; $cmd = "$($cim.CommandLine)"; $ppid = "$($cim.ParentProcessId)" }
            $info.path = $path; $info.cmd = $cmd
            $isService = $path.ToLowerInvariant().StartsWith($serviceDir)
            $isStaging = $cmd -match '\s"?-1"?(\s|$)'
            Write-WatchLog ("updater PID {0} parent {1} {2} staging={3}`r`n    path: {4}`r`n    cmd:  {5}" -f $pr.Id, $ppid, $(if ($isService) { 'SERVICE' } else { 'user/elevated' }), $isStaging, $path, $cmd)

            $match = $true
            if ($Only -eq 'Service' -and -not $isService) { $match = $false }
            if ($Only -eq 'User' -and $isService) { $match = $false }
            if ($Mode -eq 'Staging' -and -not $isStaging) { $match = $false }
            if ($Mode -eq 'NonStaging' -and $isStaging) { $match = $false }
            if ($PathFilter -and $path -notmatch $PathFilter) { $match = $false }
            if ($Action -eq 'Observe') { $match = $false }
            if ($MaxHits -gt 0 -and $hits -ge $MaxHits) { $match = $false }
            if (-not $match) { Write-WatchLog "    not attaching (filters, Observe, or maxHits reached)"; continue }

            if ($Action -eq 'KillOnAttach') {
                # Kill only once the updater has written "applying" to its
                # secure status (service run) or after -KillDelayMs: killed
                # earlier, the service finds no "applying" status, writes no
                # failure code, and the run is not the "failed staging" of P7.
                $t0 = Get-Date
                $created = if ($cim -and $cim.CreationDate) { $cim.CreationDate } else { $t0 }
                $secure = Join-Path (Split-Path $serviceDir -Parent) 'UpdateLogs'
                while (((Get-Date) - $t0).TotalMilliseconds -lt [Math]::Max($KillDelayMs, 15000)) {
                    $st = Get-ChildItem -LiteralPath $secure -Filter '*.status' -ErrorAction SilentlyContinue |
                        Where-Object { $_.LastWriteTime -ge $created.AddSeconds(-1) } | Select-Object -First 1
                    if ($isService -and $st -and ((Get-Content -LiteralPath $st.FullName -Raw -ErrorAction SilentlyContinue) -match 'applying')) {
                        Write-WatchLog "    secure status $($st.Name) = applying after $([int]((Get-Date) - $t0).TotalMilliseconds) ms"
                        break
                    }
                    if (-not $isService -and ((Get-Date) - $t0).TotalMilliseconds -ge $KillDelayMs) { break }
                    Start-Sleep -Milliseconds 50
                }
            }
            $start = New-StartScript $pr.Id
            $cdbLog = Join-Path $Out "cdb-$($pr.Id).log"
            $cdbArgs = @('-p', "$($pr.Id)", '-y', (Join-Path $Out 'nosym'), '-cf', $start, '-logo', $cdbLog)
            $info.cdb = Start-Process -FilePath $Cdb -ArgumentList $cdbArgs -PassThru
            $info.attached = $true
            $info.log = $cdbLog
            Write-WatchLog "    cdb PID $($info.cdb.Id) attaching, log $cdbLog"
        }

        foreach ($k in @($known.Keys)) {
            $info = $known[$k]
            if ($info.attached -and -not $info.hit -and $info.log -and (Test-Path -LiteralPath $info.log)) {
                $text = Get-Content -LiteralPath $info.log -Raw -ErrorAction SilentlyContinue
                if ($text -match 'S3-HIT|S3-KILL on attach') {
                    $info.hit = $true
                    $hits++
                    $what = ([regex]::Match($text, 'S3-HIT[^\r\n]*|S3-KILL on attach')).Value
                    Write-WatchLog "HIT #$hits in PID ${k}: $what"
                    if ($Action -eq 'Hold') { Write-WatchLog 'HOLD: the updater is frozen. Turn the VM off from the host now: Stop-VM -Name <vm> -TurnOff -Force' ; [console]::Beep(880, 700) }
                    if ($CollectOnHit -and $Action -ne 'Hold') { $hitPending = $k }
                }
            }
            $gone = $false
            try { $gone = $info.proc.HasExited } catch { $gone = -not (Get-Process -Id $k -ErrorAction SilentlyContinue) }
            if (-not $info.exited -and $gone) {
                $info.exited = $true
                $code = ''
                try { $code = '0x{0:X8}' -f $info.proc.ExitCode } catch { $code = 'unknown' }
                Write-WatchLog "updater PID $k exited, exit code $code"
                if ($hitPending -eq $k) {
                    $hitPending = $null
                    Start-Sleep -Seconds 3   # let the service write update.status
                    Write-WatchLog "collecting step '$CollectStep' (answer no prompt until this is done)"
                    $cargs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $collectScript, '-Step', $CollectStep)
                    if ($User) { $cargs += @('-User', $User) }
                    & powershell.exe @cargs 2>&1 | ForEach-Object { Add-Content -Path $log -Value "    collect: $_" -Encoding ASCII }
                    Write-WatchLog "collection '$CollectStep' done"
                    [console]::Beep(660, 300); [console]::Beep(990, 300)
                }
            }
        }
        Start-Sleep -Milliseconds $PollMs
    }
} finally {
    Write-WatchLog "watcher stopped ($hits hit(s))"
}

<#
.SYNOPSIS
    SR1 / SR8 (SR1-prep), in the VM, ELEVATED: put one
    of the payload's reference trees (trees\from, trees\to, trees\damaged) in
    place in the install directory, as the updater (or its rollback) would.

.DESCRIPTION
    Copies every file of trees\<Tree> over the install (robocopy, always
    overwriting), deletes the files that another payload tree has and this one
    lacks (so from -> to -> from comes back to the FROM file set), and never
    touches anything else (the installer's own files: distribution\,
    uninstall\ logs, ...). Then verifies each file of the tree by sha256
    against trees\<Tree>.tree.txt. Refuses while a firefox.exe of the install
    runs. Logs to tree-log.txt in the output root.

    Uses:
      SR1 lockout      -Tree to, Invoke-Stray.ps1, -Tree from (the D1 rollback)
      SR1 repair B     -Tree to (the "copy the TO tree" repair)
      SR8              -Tree damaged (D7's tree: FROM + 152.0.6 firefox.exe, cannot start)

    Elevated in the VM (the install is in Program Files); -DryRunRoot <dir
    under work\> is the host dry run (install = <dir>\install, created from
    trees\from when missing). Exit code 0 = verified; 1 = mismatches; 2 = error.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File C:\sr\Set-InstallTree.ps1 -Tree to
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)] [string]$Tree,
    [string]$InstallDir = '',
    [string]$DryRunRoot = ''
)
$ErrorActionPreference = 'Stop'
try {
    . (Join-Path $PSScriptRoot 'SrCommon.ps1')
    # No profile is touched: the VM check is not needed, elevation is.
    $ctx = New-SrContext -What 'Set-InstallTree.ps1' -InstallDir $InstallDir -DryRunRoot $DryRunRoot -NoGuard
    $src = Join-Path $ctx.Payload "trees\$Tree"
    $listing = Join-Path $ctx.Payload "trees\$Tree.tree.txt"
    if (-not (Test-Path -LiteralPath $listing)) { throw "no $listing (trees: $((Get-ChildItem (Join-Path $ctx.Payload 'trees') -Filter '*.tree.txt' | ForEach-Object { $_.BaseName -replace '\.tree$', '' }) -join ', '))" }
    $dst = $ctx.InstallDir
    if (-not $ctx.DryRun) {
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'run this elevated (Run as administrator)' }
        if (-not (Test-Path -LiteralPath (Join-Path $dst 'firefox.exe'))) { throw "$dst has no firefox.exe: install Firefox first (Install-Firefox.ps1)" }
    } else {
        New-Item -ItemType Directory -Force -Path $dst | Out-Null
    }
    if ((Get-SrFirefox $ctx).Count -gt 0) { throw "Firefox is running from $dst`: quit it first" }

    function Read-Listing([string]$path) {
        $m = [ordered]@{}
        foreach ($l in Get-Content -LiteralPath $path) {
            $f = $l -split "`t"
            if ($f.Count -ge 3) { $m[$f[2]] = @{ Size = [int64]$f[0]; Sha = $f[1] } }
        }
        return $m
    }
    $want = Read-Listing $listing
    $known = @{}
    foreach ($t in Get-ChildItem -LiteralPath (Join-Path $ctx.Payload 'trees') -Filter '*.tree.txt') {
        foreach ($k in (Read-Listing $t.FullName).Keys) { $known[$k.ToLowerInvariant()] = $k }
    }
    $t0 = Get-Date
    & robocopy.exe $src $dst /E /IS /IT /COPY:DT /DCOPY:T /R:2 /W:1 /XJ /NFL /NDL /NJH /NJS /NP | Out-Null
    $rc = $LASTEXITCODE
    if ($rc -ge 8) { throw "robocopy $src -> $dst failed (exit $rc)" }
    $removed = @()
    $wantLower = @{}
    foreach ($k in $want.Keys) { $wantLower[$k.ToLowerInvariant()] = $true }
    foreach ($k in $known.Keys) {
        if ($wantLower.ContainsKey($k)) { continue }
        $p = Join-Path $dst $known[$k]
        if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force; $removed += $known[$k] }
    }
    $bad = @()
    foreach ($k in $want.Keys) {
        $p = Join-Path $dst $k
        if (-not (Test-Path -LiteralPath $p)) { $bad += "missing $k"; continue }
        $h = (Get-FileHash -LiteralPath $p -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($h -ne $want[$k].Sha) { $bad += "differs $k" }
    }
    if ($ctx.DryRun -and -not (Test-Path -LiteralPath (Join-Path $dst 'distribution\policies.json'))) {
        # Install-Firefox.ps1's policies.json, which the dry run has no installer for.
        New-Item -ItemType Directory -Force -Path (Join-Path $dst 'distribution') | Out-Null
        Copy-Item -LiteralPath (Join-Path $ctx.Payload 'policies.json') -Destination (Join-Path $dst 'distribution\policies.json')
        Write-Host 'dry run: policies.json copied into distribution'
    }
    $app = Get-SrAppIni $dst
    $line = '{0} Set-InstallTree {1} -> {2}: robocopy exit {3}, {4} file(s) verified, {5} mismatch(es), {6} removed{7}; application.ini {8} {9}; {10:N1} s' -f `
        (Format-SrTime $t0), $Tree, $dst, $rc, ($want.Count - $bad.Count), $bad.Count, $removed.Count,
        $(if ($removed.Count) { " ($($removed -join ', '))" } else { '' }), $app.Version, $app.BuildID, ((Get-Date) - $t0).TotalSeconds
    Add-Content -LiteralPath (Join-Path $ctx.Root 'tree-log.txt') -Value (@($line) + ($bad | ForEach-Object { "    $_" })) -Encoding UTF8
    Write-Host $line
    foreach ($b in $bad) { Write-Warning $b }
    if ($bad.Count) { exit 1 }
    exit 0
} catch {
    Write-Host "Set-InstallTree.ps1: $($_.Exception.Message)" -ForegroundColor Red
    exit 2
}

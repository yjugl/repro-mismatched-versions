# Test IDs

The short IDs used throughout this repository (code comments, `--help`
text, `CLAUDE.md`, `README.md` and the scripts under `docs/`) label the
harness's features, the test scenarios it runs, and the runs of those
scenarios. An ID with a `-run` suffix (`G9-run`, `SR4-run`) names the run of
that scenario; the same ID without the suffix names the scenario or the
harness feature. Most features carry the ID of the scenario they were built
for; the scenario families are listed below.

Pairs: "pre-fix" / "post-fix" = an updater without / with the DRAFT phase
(152-155 / 156+). The main pairs are `152.0.6 -> 153.0` (pre-fix, the
default), `156.0b5 -> 157.0b1` (post-fix beta), `156.0.1 -> 157.0` and
`155.0.1 -> 157.0` (release), `157.0b1 -> 157.0b2` (same major).

## Abbreviations and single letters

- **FROM / TO / TO2** — the installed version, the update's target, and the target of a further update in a chain.
- **N / N+1** — the installed `firefox.exe` before the update, and the target `firefox.exe`.
- **S** — a stale `firefox.exe.moz-backup` (a backup the current updater run did not create), usually the 152.0.6 exe planted with `--stale-backup`.
- **L** — a stale backup under the alias name `firefox.exe .moz-backup` (trailing space) left by an MX run, planted with `--stale-alias-backup`.
- **P** — MX's plain slot: `add-if-not "firefox.exe.moz-backup" "firefox.exe"` (runs when no S exists at Prepare).
- **A** — MX's alias slot: `add-if "firefox.exe.moz-backup" "firefox.exe "` (writes `firefox.exe` through the trailing-space alias when S exists).
- **C0** — MX's `remove "firefox.exe.moz-backup"` (a successful update deletes S).
- **C1** — MX's `remove "firefox.exe .moz-backup"` (a successful update deletes L).
- **limit (i)-(iv)** — MX's limits: (i) S and L both present (A restores L), (ii) patched files (`xul.dll`, `omni.ja`, `browser/omni.ja`) stay exposed, (iii) complete MARs need MXC / MXCK, (iv) signing and packaging of a trailing-space entry untested.
- **K1** — `--kill-at-discard xul.dll`: the updater killed in `Finish(OK)` just before `xul.dll.moz-backup` is deleted (4 backups left: `xul.dll`, `browser/omni.ja`, `omni.ja`, `firefox.exe`).
- **K2** — `--kill-at-discard firefox.exe`: killed just before `firefox.exe.moz-backup` is deleted (only that backup left).
- **R1** — risk: the updater dies in `Finish(OK)`, leaving old backups next to new files (S2, G9-run).
- **R2** — risk: a backup survives a successful update because something holds it when `Finish(OK)` deletes it (scanner, open handle; S6, S7).
- **R3** — risk: the updater killed between `firefox.exe`'s renames, leaving no `firefox.exe` (S8).
- **Fd / Fe / Fa / Ok** — failure triggers: a DRAFT failure; an EXECUTE failure before `firefox.exe`'s action; an EXECUTE failure after it; no failure. (In the X table, **Fa** is also the row "disk full in A's own write", 155 partial MX with S: clean rollback.)
- **MR1 / MRA / MG / MC / MCL** — the manifest variants (`--manifest-variant`): `remove "firefox.exe.moz-backup"`; a `remove` of every patched/added/removed path's backup; the `rmdir "firefox.exe.moz-backup/"` guard; a complete MAR's `remove` of every added/removed path's backup; MC plus `firefox.exe` last.
- **MX / MXC / MXCK** — the MAR-only fix (phase J): P + A + C0/C1 in a partial; the same in a complete MAR with `type "partial"`; the same keeping `type "complete"` with a TO `precomplete` lacking `remove "firefox.exe"`.
- **B1** — the proposed updater fix: `backup_restore` only restores backups this run created (logs `not restoring a backup that this run did not create`, `REFUSED` in `--scan-logs`); tested in H7-run / O15-run with a local build.
- **B2, B5, B6** — further proposed fixes: B2 = cleanup of stale backups by complete MARs (MC) and the `rmdir` guard (MG); B5 = telemetry (what would give a population rate, S9); B6 = the `firefox.exe`-last order (MCL).
- **P1-P8** (S3, `docs/s3-vm/`) — the source predictions for the S3 Maintenance Service chain (service failure code, UAC elevation, what the elevated updater restores, variants).
- **P1-P11** (SR1 / SR8, `docs/sr-vm/`) — the source predictions for SR1 / SR8 in the VM (profile creation, seed, stray, downgrade window, Create New Profile, repairs, Exit variant, the D7 tree, reinstall, Refresh).
- **M** (S3) — the main S3 run: K1 under the Maintenance Service, UAC accepted.
- **V1 / V2 / V3** (S3) — S3 variants: UAC declined; staging on and the staging updater killed; power loss at K1.
- **U352, U747, U153, ...** (session restore) — `upgrade.jsonlz4-<build ID>` named by the build ID's last three digits.

## Profile downgrade and stale backups

### Phase A: foundations

- **A1** — version-keyed FROM base (`install-base/firefox-<from>/`) with a sanity check of the reference trees ("pre-A1 base" = the old unversioned `install-base/firefox/`).
- **A3** — confirmation that the 156.0b5 updater is post-fix (DRAFT lines), and the 157.0b1 manifest order; "the A3 convention" numbers manifest lines without the `type` line.
- **A4** — the updater's callback isolated from the developer's profiles (`cbprofile/`, `--headless --new-instance --profile`).

### Phase B: observing the profile

- **B1** (harness) — `src/profile.rs`: the `compatibility.ini` stamp and the `AHEAD` / `NOT-AHEAD` / `NO-STAMP` verdict (see also B1, the updater fix, above).
- **B2** (harness) — the profile verdict in every sweep attempt (`profile-status.txt`).
- **B3** — the relaunch primitive that detects a lockout (`relaunch_on_profile`: `LOCKOUT` / `STARTED` / `CRASHED` / ...); found that the headless downgrade message is a real message box on Windows.
- **B4** — `--swap-test` (D0).
- **B5** (harness) — `--relaunch-check` in the sweep.
- **B6** (harness) — the harness's own `tobedeleted\updater.exe` leftover told apart from real dirt (`--split-dirty`); found that real Firefox runs the updater in place.

### Phase C: deterministic control of the update

- **C2** — `--hold <FILE>`: a manifest target held without `FILE_SHARE_DELETE`, so the stock signed updater fails (`failed: 7`) and rolls back.
- **C3** — `--pause-at` + `--stray-exit`: the updater suspended at a chosen file, a stray Firefox launched on the half-updated tree, then resumed.
- **C4** — the failure point that gives a lockout with the post-fix pair: complete MAR, `--pause-at commit:FILE` (oplock on `FILE.moz-draft`) and `--hold-draft`.

### Phase D: the downgrade tests

- **D0** — `--swap-test`: TO stamps a profile, FROM relaunched on it: `LOCKOUT` (race-free positive control, with negative and `--allow-downgrade` controls).
- **D1** — deterministic lockout, post-fix: complete MAR, pause at `commit:browser/omni.ja`, stray killed, held draft: `ROLLBACK` + `AHEAD` + `LOCKOUT`.
- **D2** — stray alive vs. dead through the rollback: **D2a** post-fix, stray kept alive (`--stray-exit keep`); **D2b** pre-fix, stray kept alive (`DAMAGED` + `NOT-AHEAD`); **D2c** pre-fix, stray killed before the rollback (`ROLLBACK` + `AHEAD` + `LOCKOUT`).
- **D3** — natural race, post-fix partial (`--delays 0 --iterations 20`, also `--launch-during firefox.exe` / `xul.dll`).
- **D4** — natural race, pre-fix control (`152.0.6 -> 153.0`).
- **D5** — natural race, post-fix, complete MAR.
- **D6** — pre-fix updater straight to 157, complete MAR (`155.0b5 -> 157.0b1`).
- **155-run** — the recorded runs behind D6.
- **D7** — a stale `firefox.exe.moz-backup` restored by a DRAFT-phase rollback (post-fix partial, `--stale-backup` + `--block-draft`): `DAMAGED`, does not start.
- **D7c** — D7 on a complete MAR (restored through `FINISH ADD firefox.exe`).
- **D7-ctl** — D7's controls: (a) no stale backup: clean rollback; (b) no failure: update succeeds, stale backup discarded.
- **D8** — D7's shape with a pre-fix updater (EXECUTE failure before `firefox.exe` via `--hold`).

### Phase F: stale `.moz-backup` restored by a rollback

- **F1** (harness) — `--stale-backup FILE[=SRC]` and `--block-draft FILE`, with the per-backup fate report (`restored` / `discarded` / `left`).
- **F2-run** — D7 / D7c / D8 and controls, post- and pre-fix (3/3 as predicted); added the closing of the startup message box in `verify_startup`.
- **F3-run** — re-check of D8's `--verify` STARTED result (a real start, not an unclosed dialog).
- **F1-F7** (source facts, phase J) — the updater facts MX relies on: F1 `backup_restore` / `Finish(error)` coverage; F2 nothing moves a backup before a DRAFT failure's `Finish`; F3 `add-if` / `add-if-not` skips; F4 Win32 trailing-space normalization; F5 only `add` works through the alias; F6 one MAR entry per slot; F7 `type "complete"` runs the FROM `precomplete` first.

### Phase G: realistic scenarios with the stock signed updaters

- **G1** — `--candidates <N>`: TO MARs from `candidates/<to>-candidates/build<N>/`, and the manifests in `docs/manifest-*.txt`.
- **G2** — the `update.log` signature of a restored stale backup (`logscan.rs`, `--scan-logs`; also refused / failed restores).
- **G3** — `environment.txt` in every snapshot (Defender, elevation, service, updater identity).
- **G4** — `--corrupt-source FILE`: one byte of an installed patch target flipped (source CRC failure).
- **G5-run** — S1 on the release pair `156.0.1 -> 157.0`.
- **G6-run** — S1 on `155.0.1 -> 157.0` (pre-fix updater, reordered partial).
- **G7** — `--kill-at-discard <FILE|first>`: kill the updater in `Finish(OK)` before a `.moz-backup` is discarded (leftover backups, `kill-at-discard.txt`).
- **G8** — `--chain same|complete` / `--chain-mar`: after the kill, TO stamps the profile and a second update runs with the installed updater.
- **G9-run** — S2 end to end (R1 chain): K1 / K2, then (a) the same partial again, (b) / (c) the complete fallback succeeding / failing in DRAFT, (d) the staged complete fallback (`--staged` with `--chain`, `--chain-next`).
- **G10** — `--staged`: staging into `install\updated\`, then the replace request.
- **G11-run** — S4: staging carries a stale backup into the new installation.
- **G12** — callback-lock probes: `--probe-open`, `--hold-at-trigger`, `--stray-before`.
- **G13-run** — S7: the update with and without the callback lock.
- **G14-run** — S9: how readily each updater leaves backups in natural races.
- **G15** — `--scanner <ms>`: a security-software-like scanner thread holding new install files (`scanner.txt`).
- **G16** — S10, the real UI: `--callback-profile same` (O3) and `--relaunch-visible` (O5).
- **G17** — `--scanner-share` / `--scanner-retry` (share mode, scan once the writer closes the file).
- **G17-run** — S6 scanner runs with the 156 updater.
- **G17b-run** — S6 with the 155 updater, and the on-close scanner.
- **G18** — why the release-pair K1/K2 trees crash silently instead of showing the downgrade dialog (`ModuleLoadInfo` size change, bug 2057112).

### Phase H: modified MARs with updaters that accept unsigned MARs

- **H1** — modified-MAR support: `--manifest-variant`, `--manifest-insert-after-type`, `--manifest-file`, `--custom-updater-inplace`, `--expect-signature-failure` (the M0 negative control).
- **H2-run** — M0: each custom unsigned-MAR updater behaves like the stock one ("H2+" = the runs that use them).
- **H3-run** — M2, M6, M9: would `remove "firefox.exe.moz-backup"` fix it?
- **H4-run** — M1, M3-M5, M7, M8: the rest of the 156 partial matrix (including the pure EXECUTE failure Fe, `--pause-at commit:FILE --hold-draft --no-stray`).
- **H5-run** — M10-M14: the 155 partial matrix (forward-order rollback).
- **H6-run** — M15-M19: the complete-MAR matrix, 156 updater.
- **H7-run** — U1: the B1 updater fix against real MARs.

### Phase I: admin- and VM-only scenarios

- **I1** — `--install-root <DIR>` (install on another volume), `--fill-to FILE` (filler so space runs out at FILE), on small test volumes (`Z:`, 495 MB; `Y:`, 1.5 GB).
- **I2a-run** — S5, early: disk full on the small volume (at or before `xul.dll`).
- **I2b** / **I2b-run** — S5, late: space runs out after `xul.dll` (at `firefox.exe`); added `--fill-slack`.
- **I3-run** — M20-M22: complete MARs with the 155 updater under disk full.
- **I4** — S3: the Maintenance Service chain in a VM (`docs/s3-vm/`; not run); also the `--scan-logs` pickup of elevated and service updater logs.

### Phase J: a MAR-only fix, `firefox.exe` through a per-run slot

- **J1** — harness support for MX, MXC and MXCK (`--manifest-variant MX|MXC|MXCK`, `--stale-alias-backup`, `--from-precomplete-no-exe`, alias-aware log scan and report).
- **J2-run** — X1-X10: MX on the 156 partial (reverse-order rollback).
- **J3-run** — X11-X15: MX on the 155 partial (forward-order rollback).
- **J4-run** — X16-X23: complete MARs (MXC, MXCK) and staged updates.
- **J5-run** — X24-X27: MX in the S2 chains.

## O-series follow-ups (profile downgrade)

- **O1** — the release pair `156.0.1 -> 157.0` for D1-D3 (superseded by G5-run).
- **O2** — nightly across a merge day: `--from-version` / `--to-version`; the D1 shape gives `LOCKOUT` 3/3.
- **O3** — the updater's callback on the stray's profile (`--callback-profile same`), run in G16: downgrade block (stray dead) / profile locked (stray alive).
- **O4** — Firefox-driven updates instead of calling `updater.exe` directly (not done; the service flow is I4's).
- **O5** — non-headless observation of the downgrade window (`--relaunch-visible`, run in G16).
- **O6** — snapshot rename with a kept stray: `kill_tree` waits for exits, `rename_retry` reaps processes under `work/<run>\`.
- **O7** — D8 with a genuinely older exe on the pre-fix complete path (`155.0b5 -> 157.0b1`): 3/3 `DAMAGED`, does not start.
- **O8** — documentation corrections after phase F.
- **O9** — comparison of the `candidates/` 157.0 MARs with the `releases/` ones (open).
- **O10** — `--tag <prefix>` for run and snapshot names.
- **O11** — the stray's spawn result and early exit recorded (`StrayInfo`, the `stray:` line); found that the callback lock stops a natural-race stray (error 32).
- **O12** — leftover `*.moz-draft` listed as residue next to `*.moz-backup`.
- **O13** — `--callback-remote`: the callback remotes into a live stray (exit 0, no dialog).
- **O14** — `153.x -> 154.0` old-order partial: closed from source (no such partial has the old order; G14's premise corrected).
- **O15-run** — U1 coverage gaps: the B1 build under disk full, staged, and on the release pair.
- **O16** — cleanup of leftover `*.moz-backup` files, proposed as U2.
- **O17** — the next 155 partial on I2a / I2b `DAMAGED` trees: `failed: 6` at the first patch, trees unchanged.
- **O18-run** — the release pair for H3/H4/H6 (M2, M3, M16, M17): same as beta.
- **O19** — a planted backup's fate judged by content (`BackupFate::Replaced`).
- **O20** — documentation corrections after G18 / I3 / I4.
- **O21** — launch of the scanner-made tree (old `firefox.exe`, new rest): the platform-version message box, not a crash.
- **O22** — ESR dot-release mixed trees (`153.3.0esr -> 153.4.0esr`, `140.16.0esr -> 140.17.0esr`): ESR support, G18's silent crash confirmed.
- **O23** — limit (i) from a forward-order kill (X29).
- **O24** — the genuine MAR after an MX run left L (`--chain-manifest-variant genuine`, X28).
- **O25** — release tooling vs. a trailing-space MAR entry name (source reading).
- **O26** / **O26-run** — natural races whose stray never started: re-run with the `stray:` line recorded.
- **O27** — `--trim` for kept snapshots and `--min-free`.
- **O28** — S + L via a killed genuine update, then a failed MX update (`--chain-kill-at-discard`, `--chain-next same`, `--chain-next-custom-updater`; X30).
- **O29** — O28's chain with the B1 updater in step 3 (not run).

## Scenario families (S, M, U) and the X rows

S = realistic scenarios with the stock signed updaters (phases G and I),
M = modified MARs (phase H), U = updater changes, X = the MAR-only fix MX
(phase J).

- **S1** — release pairs `156.0.1 -> 157.0` and `155.0.1 -> 157.0` (G5-run, G6-run).
- **S2** — R1 end to end: updater killed in `Finish(OK)`, then the retry or the complete fallback, variants (a)-(d) (G7, G8, G9-run).
- **S3** — the Maintenance Service chain driven by Firefox, in a VM (I4).
- **S4** — staging carries stale backups forward (G11-run).
- **S5** — disk full during DRAFT or the `add` actions (I1, I2a-run, I2b-run).
- **S6** — a security-software-like scanner (G15, G17-run, G17b-run).
- **S7** — the callback lock, present and absent (G12, G13-run).
- **S8** — R3 (updater killed between `firefox.exe`'s renames), then a reinstall (VM, not run).
- **S9** — natural races as a frequency proxy for leftover backups (G14-run).
- **S10** — the real UI: callback on the same profile, non-headless dialog (G16).
- **M0** — the genuine MAR with a custom updater (baseline), and the validation of each custom build (H2-run, `--expect-signature-failure`).
- **M1-M9** — 156 partials (156.0.1 build): M1 baseline DRAFT failure; M2 / M3 / M4 / M5 MR1 with DRAFT / EXECUTE / EXECUTE without S / success; M6 / M7 MG with and without S; M8 MRA; M9 MR1 / MG in the S2 retry.
- **M10-M14** — 155 partials (forward order): M10 baseline, M11 MR1, M12 / M13 genuine / MR1 with an EXECUTE failure after `firefox.exe`, M14 MG.
- **M15-M19** — complete MARs, 156 updater: M15 baseline (= D7c), M16 MC with a DRAFT failure, M17 MC with the D1 trigger, M18 MC staged, M19 MCL with a late hold and a stray. **M17c** = M17's genuine-MAR control; **M18c** = M18's genuine staged control.
- **M20-M22** — complete MARs, 155 updater, disk full (I3-run): M20 genuine (**M20c** = its control snapshot), M21 MC (**M21n** = without S), M22 MCL.
- **U1** — the B1 updater fix against real MARs (H7-run, O15-run).
- **U2** — proposed updater change: discard every target's stale `*.moz-backup` before `Prepare` (O16; not built). **U2a-U2g** = its test rows (success, DRAFT, EXECUTE, S2 retry, complete fallback, staged, held S).
- **X1-X10** — MX on the 156 partial: DRAFT / EXECUTE / success with S, without S, with L (X7, X9), with S + L (X8, limit (i)), and the release pair (X10).
- **X11-X15** — MX on the 155 partial (forward order).
- **X16-X23** — MXCK with an unchanged `precomplete` (X16), MXC (X17-X20, X22 with disk full), MXCK with a clean `precomplete` (X21), staged (X23).
- **X24-X27** — MX in the S2 chains: K1 then MX retry (X24, limit (ii)), MX in step 1 too (X25; **X25c** = the trial killed at C0's own discard), K2 then MX retry (X26), K1 then MXC complete fallback (X27).
- **X28** — O24: the genuine MAR after an MX run left L.
- **X29** — O23: a forward-order failed MX run killed on A's restore (S + L reached, `firefox.exe` destroyed).
- **X30** — O28: three steps reaching limit (i) with a stale L without planting.

## Session restore

### The questions

- **SR0** — baseline: seed, restore and report on pristine FROM / TO trees.
- **SR1** — lockout, "Create New Profile", then a repaired install (VM). **SR1-run**: the VM run (pending).
- **SR2** — the stray on the seeded profile restores and writes the session, then the rollback.
- **SR3** — mixed trees that start: is the session restored, what is written?
- **SR4** — file rotation after a launch that did not restore.
- **SR5** — retry loop: alternating build IDs overwrite upgrade backups.
- **SR6** — `browser.startup.page` in `prefs.js` across the update paths. **SR6b** — the same and the session under disk full.
- **SR7** — crash loop with default settings (`about:sessionrestore`, Troubleshoot Mode).
- **SR8** — reinstall and Refresh as the user's fix (VM). **SR8a-SR8f** = its VM variants: uninstall + reinstall; reinstall over the tree; Refresh; Refresh from the uninstaller; command-line Refresh; Refresh right after a crash. **SR8-run**: the VM run (pending).
- **SR9** — newer session data read by an older same-major build.
- **SR0-run, SR2-run ... SR9-run, SR6b-run** — the runs of those questions.
- **SR1-prep** — the SR1 / SR8 VM scripts (`docs/sr-vm/`).

### Harness features and source checks

- **SR-A1** — session-store source facts checked at the release tags, and the per-pair schema survey.
- **SR-B1** — `src/session.rs`: mozlz4, session summaries, seed verdicts, `--session-report`.
- **SR-B2** — the visible session launch with clean / kill exits and loopback marker URLs (`--session-launch`).
- **SR-B3** — `--seed-session`, `--session-seq` and `session-status.txt`.
- **SR-C1** — `--mix` (FROM plus chosen TO files) and the `+nopage` / `+strip` step mods.
- **SR-D1** — seeded profiles in the sweep, `--session-relaunch`, `prefs.js` checks.
- **SR-D2** — strays that live past their first session write (`--stray-exit kill-after-write|close`, `--stray-visible`).
- **SR-E1** — `--seed-from <DIR>`: continue on an earlier run's profile.
- **SR-E2** — `--profile-root <DIR>` and `--fill-profile`: the profile on another (small) volume.
- **SR-F1** — UI Automation clicks: the downgrade window's buttons and `about:sessionrestore` (`+click=`, `--relaunch-click`).
- **SR-H1** — the answers and the write-up.

### SR-O follow-ups

- **SR-O1** — visible clean exits that hang after the final write: the hang capture (`hang.rs`); the natural cases are a 30 s Glean shutdown stall.
- **SR-O2** — the recovery files after a clean exit.
- **SR-O3** — the updater's callback on the seeded profile.
- **SR-O5** — visible launches that never finish delayed startup (the early blank window stall), `--drop-window-geometry`.
- **SR-O6** — no harness-launched Firefox can update itself (`update_lock.rs`, the per-install update mutex).
- **SR-O7** — Troubleshoot Mode restarts followed across the launch tree (`launch_tree.rs`), startup-crash tracking.
- **SR-O8** — the `STALLED` verdict and `--stall-check`.
- **SR-O9** — the `+purge` step mod (`MOZ_PURGE_CACHES=1`) and the cache column.
- **SR-O10** — the `NO-START` verdict for a startup message box other than the lockout's.
- **SR-O11** — CLEAN-THEN-KILLED for the `--stray-exit close` stray.
- **SR-O12** — `--callback-visible`: the updater's callback driven as a visible session launch.
- **SR-O13** — a starved host reads `SLOW`, not `NOT-RESTORED`.
- **SR-O14** — `+pref=<NAME>=<VALUE>`; clear history on shutdown.
- **SR-O15** — Troubleshoot Mode restarts in the other launch paths, `--startup-crashes <N>`.
- **SR-O16** — Troubleshoot Mode on a page-1 crash recovery, `+safe`, `+click=Open+click=<NAME>`.
- **SR-O17** — the remaining visible-callback shapes, `--callback-exit`.
- **SR-O18** — `xulstore.json` per step and the window-geometry record; the ESR 140 seed stall.
- **SR-O19** — Bugzilla draft: the early blank window stall.
- **SR-O20** — Bugzilla draft: Glean's 30 s shutdown stall.
- **SR-O21** — harness launches fake every Glean upload (`telemetry.fog.test.localhost_port = -1`, `--glean-upload`).
- **SR-O22** — no harness crash reaches Mozilla (`crash_report.rs`: `MOZ_AUTOMATION`, dead report URL).
- **SR-O23** — isolated crash data in `work\crash-home\`, ESR 140's `curl` sent to a dead proxy, crash-reporter helpers not counted as crashes.
- **SR-O24** — `check_install` on every launched tree: a 141-147 tree (whose crash client uploads with no way to stop it) is refused on every launch path.

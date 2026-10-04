# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A single-binary Rust harness (Windows only — supports win64, win32, win64-aarch64 via `--platform`) that reproduces
[bug 1681745](https://bugzilla.mozilla.org/show_bug.cgi?id=1681745) — a Firefox
startup crash caused by a **mixed-version install tree**. It downloads genuine
Mozilla release or nightly MARs, reconstructs the signed "from" build, then drives a
launch-during-update file-lock race until `updater.exe` leaves the tree with
binaries and `omni.ja` from two different versions. See `README.md` for the full
background narrative; this file is the fast orientation.
Two extensions reuse the machinery: profile-downgrade tests and,
on the `session-restore` branch, session restore after a failed update.

## Commands

```powershell
cargo run --release                              # full default sweep, 152.0.6 -> 153.0 (callback on by default)
cargo run --release -- --prepare-only            # just download + extract assets, then stop
cargo run --release -- --iterations 8 --verify   # hit the race harder; auto-launch to confirm the failure
cargo run --release -- --delays 6000,7000,8000,9000 --iterations 8 --verify   # focus the race window
cargo run --release -- --delays 0 --iterations 20 --trim   # O27: snapshots keep install\ only for each delay's iter1 + DAMAGED/LOCKOUT (profiles cut to compatibility.ini); any sweep stops before an attempt below --min-free (default 2G, 0 = off) free on work\'s volume
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 2 --no-stray --tag o10  # O10: snapshots work/o10-adaptive-iter{1,2}-<STATE> (every work/<run> name, also lock-test/swap/interrupt*)
cargo run --release -- --no-callback             # omit updater callback args (not the real flow, but can expose different timing)
cargo run --release -- --from 152.0.6 --to 153.0 # different version pair
cargo run --release -- --from 156.0.1 --to 157.0 --candidates 1 --prepare-only  # TO complete + partial from candidates/157.0-candidates/build1/ (G1)
cargo run --release -- --nightly --version 155.0a1 --from 20260728095222 --to 20260728214328  # nightly builds by build ID
cargo run --release -- --from 153.3.0esr --to 153.4.0esr --candidates 3 --kill-at-discard xul.dll --chain same --iterations 1  # ESR (O22): channel firefox-mozilla-esr, archive names (153.0esr, 153.4.0esr)
cargo run --release -- --nightly --from-version 157.0a1 --to-version 158.0a1 --from 20260910085851 --to 20260910143252 --complete-update  # O2: across a merge day (per-side versions; the merge-day partial has expired from the server)
cargo run --release -- --classify work/<run>-DAMAGED # content-classify an existing tree, no race
cargo run --release -- --interrupt-test             # kill updater mid-update, verify Firefox starts + updates still apply (bug 2060275)
cargo run --release -- --interrupt-test --complete-update  # same but interrupt during a complete-MAR update
cargo run --release -- --nightly --version 155.0a1 --from <id1> --to <id2> --interrupt-test  # both builds must be post-fix (FROM provides updater.exe)
cargo build --release
```

Profile-downgrade tests (D0-D4):

```powershell
cargo run --release -- --swap-test               # D0: TO stamps a profile, FROM relaunched on it -> expect LOCKOUT; exit 0 if all controls hold
cargo run --release -- --iterations 1 --pause-at new-binaries --stray-exit kill --hold dependentlibs.list --relaunch-check  # deterministic stray (D2c shape): ROLLBACK + AHEAD + LOCKOUT on 152.0.6 -> 153.0
cargo run --release -- --iterations 3 --pause-at new-binaries --stray-exit keep --hold dependentlibs.list --relaunch-check  # D2b: stray alive through rollback, pre-fix
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check  # D1: post-fix, ROLLBACK + AHEAD + LOCKOUT (D2a: --stray-exit keep)
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 20 --relaunch-check --split-dirty  # D3: natural race, post-fix (also with --launch-during firefox.exe / xul.dll)
cargo run --release -- --delays 0 --iterations 20 --relaunch-check --split-dirty  # D4: natural race, pre-fix control
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 3 --no-stray --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --block-draft xul.dll.sig --verify  # D7: stale firefox.exe.moz-backup restored by a DRAFT-phase rollback (post-fix): DAMAGED
cargo run --release -- --delays 0 --iterations 3 --no-stray --stale-backup firefox.exe --hold xul.dll.sig --verify  # D8: same, pre-fix updater, EXECUTE failure before firefox.exe
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --corrupt-source xul.dll.sig  # G4: source CRC mismatch, fails in DRAFT (EXECUTE pre-fix): ROLLBACK
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --iterations 1  # G7 K1: kill the updater in Finish(OK) before xul.dll.moz-backup is deleted: 4 backups left (K2: firefox.exe; `first` with --complete-update)
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain same --iterations 1 --relaunch-check  # G8: K1, TO stamps ffprofile, same partial again with the installed 157 updater: DAMAGED + AHEAD + LOCKOUT
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain-mar 157.0b1-157.0b2 --block-draft xul.dll --iterations 1  # G8: step 2 = next-version partial (third reference tree), DRAFT failure
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain complete --staged --chain-next 157.0b1-157.0b2 --block-draft xul.dll.sig --iterations 1 --relaunch-check  # G9-run S2 (d): staged complete step 2 carries the 4 backups, step 3 DRAFT failure restores them: DAMAGED + LOCKOUT
cargo run --release -- --from 156.0b5 --to 157.0b1 --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe --manifest-variant MX --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --kill-at-discard xul.dll --chain complete --chain-kill-at-discard firefox.exe --chain-next same --chain-next-custom-updater UPDATER_BINARIES_NO_VERIF/157.0/updater.exe --iterations 1 --relaunch-check  # O28: step 1 leaves L, killed genuine complete leaves S, step 3 MX fails (failed: 4): L restored, DAMAGED + AHEAD (limit (i))
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain same --chain-custom-updater UPDATER_BINARIES_NO_VERIF/157.0/updater.exe --chain-manifest-variant MR1 --iterations 3 --relaunch-check  # H3-run M9: the retry with MR1 still restores the 4 backups (DAMAGED + LOCKOUT); MG: failed: 46 in PREPARE, tree stays 157
cargo run --release -- --from 156.0b5 --to 157.0b1 --staged --iterations 1 --split-dirty  # G10: staging into install\updated\ (pid -1), then the replace request (0/replace): UPDATED-DIRTY (only the running updater in tobedeleted\)
cargo run --release -- --from 156.0b5 --to 157.0b1 --iterations 3 --pause-at firefox.exe --probe-open firefox.exe.moz-backup  # G12/G13 S7: the callback lock blocks any open of firefox.exe.moz-backup (error 32)
cargo run --release -- --from 156.0b5 --to 157.0b1 --iterations 3 --stray-before --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --block-draft xul.dll.sig  # G13 S7: no callback lock; 156 moves the running exe to tobedeleted\ and restores S (DAMAGED); 152/155 (--hold xul.dll.sig) cannot, S left
cargo run --release -- --from 156.0b5 --to 157.0b1 --iterations 3 --stray-before --pause-at firefox.exe --hold-at-trigger firefox.exe.moz-backup  # G13 S7: backup held without FILE_SHARE_DELETE through Finish(OK): firefox.exe.moz-backup left (R2)
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --scanner 50  # G15 S6: scanner holds every created/renamed install file 50 ms (GENERIC_READ, FILE_SHARE_READ); scanner.txt
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check --callback-profile same  # G16 O3: D1 with the updater's callback on the stray's profile: DOWNGRADE BLOCK (D2a, --stray-exit keep: PROFILE LOCKED)
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit keep --hold-draft --relaunch-check --callback-profile same --callback-remote  # O13: remoting allowed (callback not headless, no --new-instance): the callback remotes into the stray (exit 0, no dialog); marker URL + stray-console.txt
cargo run --release -- --from 157.0b1 --to 157.0b2 --complete-update --iterations 1 --pause-at commit:browser/confused_fox.pdf --hold-draft --stray-exit kill-after-write --seed-session 5 --callback-profile same --callback-visible --session-relaunch tree --drop-window-geometry --tag sr-o12-s-a-kill  # SR-O12: the callback visible (no --headless, still --new-instance --profile ffprofile, MOZ_NO_REMOTE) and driven as a clean session launch (WM_CLOSE 2 s after its first recovery write): RESTORED / LOCKOUT / ... in the report and session-status.txt (row "after the updater (visible callback)"), console-callback.txt from MOZ_LOG=raw,sync,Dump:5; needs a seed and no stray alive at the callback (--no-stray, or --pause-at with --stray-exit kill|kill-after-write|close); SR-O17 --callback-exit close<secs>|wait<secs>|kill instead of that close: kept open then WM_CLOSE (a user who keeps the restarted Firefox open), killed later (crash / power loss), or killed at its first recovery write
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check --relaunch-visible  # G16 O5: relaunch without --headless; the Gecko downgrade window is recorded (UIA text) and closed: LOCKOUT
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --no-stray --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --pause-at commit:xul.dll --hold-draft --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe --manifest-variant MR1  # H4 M3: Fe (pure EXECUTE failure at xul.dll, no stray): ROLLBACK, S back under firefox.exe.moz-backup
cargo run --release -- --from 156.0b5 --to 157.0b1 --manifest-variant MR1 --expect-signature-failure --iterations 1  # H1 / M0 negative control: stock updater refuses the rewritten MAR (failed: 19), tree byte-identical to FROM; exit 0
cargo run --release -- --from 156.0.1 --to 157.0 --candidates 1 --manifest-variant MG --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe  # H1 shape for H2+: a rewritten MAR applied by an updater that accepts unsigned MARs (complete: --complete-update --manifest-variant MC --custom-updater-inplace)
cargo run --release -- --from 156.0b5 --to 157.0b1 --manifest-variant MX --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe --delays 0 --iterations 1 --no-stray --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe  # J1: MX with S: A (alias "firefox.exe ") runs, S deleted by C0: UPDATED (MXC/MXCK: --complete-update --custom-updater-inplace)
cargo run --release -- --from 156.0b5 --to 157.0b1 --manifest-variant MX --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe --delays 0 --iterations 1 --no-stray --stale-alias-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --block-draft xul.dll.sig  # J1/X7: L planted, P runs, DRAFT failure: ROLLBACK, L left
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --delays 0 --iterations 1 --no-stray --install-root Z:\i1  # I1 / S5: install on the 495 MB volume Z:, out of space at xul.dll's draft (failed: 70), ROLLBACK, tree copied back to work/, Z: left empty
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --install-root Y:\i1 --fill-to firefox.exe  # I1: filler sized so space runs out halfway through firefox.exe's draft (refused with the budget if out of reach, e.g. on Z:)
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 2 --no-stray --install-root Y:\i2b --fill-to firefox.exe --fill-slack 768K  # I2b: the 156 partial runs out at firefox.exe's draft (default target: one action early); with --stale-backup S restored
cargo run --release -- --profile-status work/<run>   # print a run's profile verdict (read-only)
cargo run --release -- --session-report work/<run>   # SR-B1: session files, prefs, load pick and seed verdict of every profile under <run> (read-only, no prepare)
cargo run --release -- --from 157.0b1 --to 157.0b2 --session-launch clean,kill --tag sr-b2  # SR-B2: FROM copied to work/sr-b2-session-launch/, one visible launch per exit mode on a fresh profile with 3 marker URLs (clean = WM_CLOSE, kill = after the first recovery.jsonlz4 write; also wait<secs>, +headless; --session-urls N, --marker-port P); session-launch.txt, exit 0 if every check holds
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq to:clean,to:clean --tag sr-b3  # SR-B3: seed work/sr-b3-session-<n>/ffprofile with FROM (page 3, 5 marker URLs, clean exit; --startup-page V, --resume-session-once, --seed-exit kill), then URL-less launches of each step's tree (from / to / <install dir>, :clean|kill|wait<secs>, +headless, +allow-downgrade) at <dir>/install: verdict RESTORED / DEGRADED / NOT-RESTORED / SLOW / LOCKOUT / NO-START / CRASHED / EXITED / NO-EXE per step, session-status.txt
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq from:clean+nopage+strip,from:clean --tag sr-c1  # SR-C1: +nopage = browser.startup.page 1 in prefs.js for that launch, the value found put back after it (step<N>/nopage/); +strip = the seed (lastSessionState, seeded closed tabs / windows / group tabs) removed from every session file the launch wrote (not previous.jsonlz4 / upgrade.jsonlz4-*): a healthy tree plays a broken one (SR4)
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 1 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check --seed-session 5 --session-relaunch all --tag sr-d1  # SR-D1: D1 on a seeded ffprofile (FROM seeds it on the staged install\ before the updater; any non-staged sweep path), then visible clean session relaunches of the tree / a TO repair / a FROM repair (--allow-downgrade if AHEAD) on profile copies; session-status.txt (seed, points after the updater / relaunch-check, SR6 prefs.js checks, relaunch verdicts); --trim keeps the session files
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 1 --pause-at commit:browser/confused_fox.pdf --stray-exit kill-after-write --hold-draft --relaunch-check --seed-session 5 --tag sr-d2  # SR-D2 (152.0.6 -> 153.0: --pause-at new-binaries --hold dependentlibs.list): at commit:browser/omni.ja the stray never writes (browser/omni.ja absent, moved by the precomplete REMOVEFILE), so pause one file later; the stray lives (updater suspended) until its first recovery.jsonlz4 write, then is killed (write-to-kill delay recorded); --stray-visible --stray-exit close: WM_CLOSE after the write, a real clean shutdown; stray-session.txt, session-after-stray/, console-stray.txt
cargo run --release -- --from 157.0b1 --to 157.0b2 --complete-update --iterations 3 --pause-at commit:browser/confused_fox.pdf --hold-draft --stray-exit close --stray-visible --relaunch-check --seed-session 5 --startup-page 1 --resume-session-once --session-relaunch tree --drop-window-geometry --tag sr2-s-b-close  # SR2-run: same-major rollback (157 updater fails there too); --resume-session-once = the pref written after the seed's exit (Restart to update); --drop-window-geometry drops xulstore.json main-window before each session launch (SR-O5)
cargo run --release -- --from 157.0b1 --to 157.0b2 --complete-update --iterations 1 --pause-at commit:browser/confused_fox.pdf --hold-draft --stray-exit kill-after-write --stray-write-any --session-relaunch tree --drop-window-geometry --marker-port 62451 --seed-from work/<prev>/ffprofile --tag sr5-k3-r2  # SR5-run retry-loop round (driver work/sr5-out/chain.sh): --stray-write-any kills at the first recovery write even without the seed (else at 20 s, after the latestBuildID flush)
cargo run --release -- --from 157.0b1 --to 157.0b2 --delays 0 --iterations 1 --no-stray --seed-from work/sr-e1-r1-pause-iter1-ROLLBACK-AHEAD-LOCKOUT/ffprofile-session-to --marker-port 62400 --session-relaunch tree --tag sr-e1-r2  # SR-E1: a second round on an earlier run's profile: ffprofile/ = a copy of DIR (no seed launch), the seed (URLs, port, FROM, prefs) from DIR's parent's session-seed.txt (copied next to it), seed-from.txt; the marker takes the seed's port if --marker-port is not given (warning if taken / different); also with --session-seq (a launch between two sweep rounds)
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq to:clean,to:clean --profile-root Y:\sr-e2 --fill-profile free=1M --tag sr-e2  # SR-E2: the --session-seq profile in Y:\sr-e2\<run>\ffprofile (seed included; consoles, step<N>\ and records stay in work\<run>\), --fill-profile BYTES|free=BYTES plants Y:\sr-e2\<run>\fill-profile.filler after the seed; per step the free space around the launch and the console's write-failure lines; profile moved/copied home at the end, profile-root.txt (--session-seq only)
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --seed-pad 64K --session-seq to:clean+hold=16K,to:clean+hold=16K,to:clean+unfill --profile-root Y:\sr6b --drop-window-geometry --tag sr6b-g64-h16k  # SR6b-run: per-step filler levels (--profile-root only): +free=<BYTES> (filler resized just before the spawn), +hold=<BYTES> (kept at BYTES during the launch by a thread: a single write call larger than BYTES fails, a file written in smaller calls such as prefs.js may get through), +unfill (space back); --seed-pad [global:|top:]<BYTES> pads the seed's session files (global = carried by every later write, top = only the file the next launch copies to its upgrade backup)
cargo run --release -- --from 156.0b5 --to 157.0b1 --seed-session 3 --session-seq "to:clean,from:clean+click=Quit" --tag sr-f1  # SR-F1: +click=<NAME> clicks a button through UI Automation (InvokePattern, uia.rs): the downgrade window's instead of WM_CLOSE (Quit / accept = its `Exit`), or about:sessionrestore's (`+click=Start New Session` / `+click=Restore Session`; crash loop: --startup-page 1 seed, from:kill,from:kill, then the click step); buttons found + clicked in session-status.txt; `Create New Profile` (extra1) refused unless BUG1681745_VM=1 (it writes the real profiles.ini)
cargo run --release -- --relaunch work/<run>-LOCKOUT --relaunch-visible --relaunch-click Quit  # SR-F1: the same click in the --relaunch / --relaunch-check relaunch (needs --relaunch-visible)
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq "from:kill,from:kill,from:kill,from:kill,from:kill,from:clean+click=Open,from:clean" --drop-window-geometry --tag sr-o7-o  # SR-O7: early crashes until the automatic Troubleshoot Mode restart (each step's `startup-crash tracking` line predicts it from prefs.js + parent.lock; starts within 10 s of last_success count no crash); the restart (outside the launch's tree, bare command line, no console) is followed, its prompt recorded and closed (= quit: TROUBLESHOOT, recent_crashes reset to 3) or +click=Open continues into Troubleshoot Mode; disk-full variant: --profile-root Y:\sr-o7 with from:clean+hold=6K steps
powershell -ExecutionPolicy Bypass -File docs\sr-vm\Prepare-SrPayload.ps1  # SR1-prep: work\sr-payload\ (C:\sr in the VM: FROM / TO / D7 trees, both full installers, policies.json, the VM scripts, the harness exe) for SR1 / SR8; the Firefox scripts refuse to run unless BUG1681745_VM=1 in a VM (-DryRunRoot work\<dir> = host dry run, fake profile root, explicit --profile)
cargo run --release -- --from 156.0b5 --to 157.0b1 --mix browser/omni.ja --prepare-only   # SR-C1: build work/mix-156.0b5-157.0b1-<hash8>/install (FROM + the listed files from TO; `binaries` = every differing file but omni.ja / browser/omni.ja), file-status.txt + mix.txt; reused if still the mix; with --session-seq a `mix:<exit>` step runs it (a mix with FROM's application.ini runs the profile's cached FROM chrome unless the step has `+purge`, SR3-run / SR-O9)
cargo run --release -- --from 152.0.6 --to 153.0 --mix omni.ja --seed-session 5 --session-seq mix:clean,mix:clean+purge --drop-window-geometry --tag sr-o9-a  # SR-O9: +purge = MOZ_PURGE_CACHES=1 for that launch only (sweep: --session-relaunch-purge); every session launch says whether its startup cache was purged (by +purge, by MOZ_PURGE_CACHES inherited from the harness's environment, by Firefox itself = compatibility.ini rewritten, or kept); the summary's cache column
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq "to:clean+pref=privacy.sanitize.sanitizeOnShutdown=true,to:clean" --drop-window-geometry --tag sr-o14-hist  # SR-O14: +pref=<NAME>=<VALUE> (repeatable) = user_pref written into prefs.js before that launch and kept (refused if user.js sets it; true / false / integer / quoted string, no + , :); clear history on shutdown wipes every session file and sessionstore-backups/ at the clean exit: LOST
cargo run --release -- --mozlz4 check work         # debugging (USAGE "DEBUGGING OPTIONS", with --update-lock-check): decode, parse, re-encode, decode every *.jsonlz4 / *.baklz4 / upgrade.jsonlz4-* (also decode|encode <IN> <OUT>)
cargo run --release -- --stall-check work           # debugging (SR-O8): the STALLED console rule (SessionStore lines, no initSession before the first shutdown line) on every console-*.txt under PATH, plus SR-O13's restore column; live launches report STALLED / SLOW / `delayed startup:` themselves
cargo run --release -- --scan-logs work path/to/update.log  # G2 stale-backup restore signature, no prepare; exit 0 if any hit
cargo run --release -- --relaunch work/<run>         # relaunch a run's tree on a copy of its profile
cargo run --release -- --from 157.0b1 --to 157.0b2 --relaunch work/<run> --startup-crashes 3 --relaunch-visible  # SR-O15: 3 counted startup crashes planted (+ a crashed previous start): the relaunch restarts into Troubleshoot Mode, followed, prompt closed: TROUBLESHOOT (also --relaunch-check, --verify, --interrupt-test, --stray-exit kill-after-write|close)
cargo run --release -- --cleanup                     # remove Firefox startup registrations (Run keys, scheduled tasks) left by harness launches, move harness crash reports out of Crash Reports\pending\ (work\crash-home\'s and the real one, SR-O22 / SR-O23) into work\crash-reports\, then exit
```

D1/D2a (deterministic lockout on the post-fix 156.0b5 -> 157.0b1 pair) use the
**complete** MAR (C4): every partial from 155 on ends with
`firefox.exe` (bug 2058594 reorder), so no partial instruction follows both new
binaries, and a start-time `--hold` on a complete update fails in the early
precomplete REMOVEFILE pass. Instead, `--pause-at commit:FILE` blocks the
post-fix updater inside FILE's draft commit with an oplock on
`FILE.moz-draft`, and `--hold-draft` keeps that handle open so the commit fails.
With `--no-stray` (H4-run, Fe) no stray is launched at the pause and
any FILE is accepted: `--pause-at commit:xul.dll --hold-draft --no-stray` is
a pure EXECUTE failure before `firefox.exe` (`failed: 7`; the held
`xul.dll.moz-draft` is left behind).

D7/D8 (phase F): `--stale-backup FILE[=SRC]` plants `FILE.moz-backup`
(SRC's bytes, or FILE's FROM content + a marker) before the updater starts;
`--block-draft FILE` creates and holds `FILE.moz-draft` so a post-fix updater
fails in DRAFT (`failed: 62`). The rollback's `Finish` runs `backup_restore`
for every action, executed or not, so the stale backup replaces FILE. The
report (and `<snapshot>/stale-backup.txt`) gives the failure phase and each
planted backup's fate: `restored` / `discarded` / `left`.
`--corrupt-source FILE` (G4, partials only) flips one byte of the installed
`patch` target FILE after staging (offset 4096 in a PE image, else the middle),
a realistic source mismatch: `CRC_ERROR` (`failed: 4`) in DRAFT (post-fix) or
EXECUTE before FILE's backup (pre-fix). The classifier reports that exact
content as `injected` (`TreeReport::mark_injected`), judged at-FROM, so a clean
rollback is `ROLLBACK`, not `DAMAGED`.

G7/G8 (S2): `--kill-at-discard <FILE|first>` arms an RH oplock on
`FILE.moz-backup` (`DraftOplock::arm_backup`, `FILE_READ_ATTRIBUTES` + full
sharing, so it works through the callback lock on `firefox.exe.moz-backup`)
once it exists; `backup_discard`'s delete in `Finish(OK)` breaks it and the
updater is terminated unacknowledged. `kill-at-discard.txt` compares the
leftover backups with the prediction (FILE's action and every later
backup-creating action, `backup_creating_actions`). `--chain same|complete` /
`--chain-mar <TO>-<TO2>` (needs `--kill-at-discard`) then stamps `ffprofile/`
with TO (`stamp_profile`) and runs step 2 with the *installed* updater
(`updater::chain_step2`); with `--chain`, `--block-draft`/`--corrupt-source`
are step-2 triggers. Step 1's records go to `<snapshot>/step1/`, step 2's to
`step2/`, both reports to `chain.txt`; the snapshot name/state, top-level
`patch/` and relaunch are step 2's. `--chain-mar` judges step 2 against
(TO, TO2) and lists matches-neither files that are at FROM. Chain exit code =
every chain ran end to end. G9-run: `--staged` with `--chain` makes step 2
staged (`chain_step2(.., staged, ..)` -> `run_staged`), and `--chain-next
<TO>-<TO2>` (after `--chain same|complete`) adds a non-staged step 3 on the
TO -> TO2 partial (`ChainCtx.steps`); the triggers then belong to step 3,
step 2's records (with `stage/`) go to `step2/`, step 3's to `step3/`.
H3-run (M9): `--chain-custom-updater PATH` (step 2 runs PATH as
`install\updater-custom.exe`, `chain_step2(.., custom_updater)`) and
`--chain-manifest-variant V` (step 2's genuine MAR edited as
`--manifest-variant V`, to `work/mars/`, `step2/updatev3.manifest.txt`;
needs `--chain-custom-updater`); not with `--chain-next` / `--staged`.
O24: `--chain-manifest-variant genuine` (`--chain same` only) makes step 2
apply the genuine signed MAR after a variant step 1 (`chain_genuine`, label
`same-genuine`; the installed stock updater accepts it).
O28: `--chain-kill-at-discard <FILE|first>` (needs `--chain-next`, not
`--staged`) kills step 2 in `Finish(OK)` (`ChainStep.kill`,
`chain_step2(.., kill)` -> `watch_kill_at_discard`, shared with step 1;
predicted on TO + step 1's predicted leftovers, `step2/kill-at-discard.txt`);
`--chain-next same` makes step 3 re-apply step 1's MAR (judged against
(FROM, TO)), `--chain-next-custom-updater PATH` gives step 3 its updater
(required when step 1's MAR is re-written).
G18: on the release pair (`156.0.1 -> 157.0`) the restored K1/K2 trees do
not show the dialog: the 156.0.1 `firefox.exe` crashes silently (0xC0000005,
relaunch `CRASHED`, no crash report) with the 157.0 `mozglue.dll` in
`DefaultLoaderObserver::Forward`, because `sizeof(ModuleLoadInfo)` grew in
157.0b3+ (bug 2057112); the beta pair (157.0b1) reaches the version checks.

G10: `--staged` (`updater::run_staged`, `StagedInfo`) runs the staging call
(`3 <patch> <install> <install>\updated first -1`, no callback, cwd
`work/<run>`), saves its log/status to `<snapshot>/stage/`, classifies
`install\updated\` against TO, then (status `applied` only) the replace
request (`... first 0/replace` + callback args). The swap leaves the running
FROM `updater.exe` as `install\tobedeleted\rep<guid>` (`install.bak` could
not be deleted), so a success is `UPDATED-DIRTY (only tobedeleted\updater.exe)`
with `--split-dirty`. Staged sessions (updater source, `sStagedUpdate`) skip
DRAFT and create no backups (`--block-draft` refused); `--corrupt-source`
fails staging in EXECUTE (`failed: 4`, no replace). With `--chain`: step 2.

G12 (S7, callback lock): `--probe-open FILE` / `--hold-at-trigger FILE` need
`--pause-at` and replace the stray there (so no `--stray-exit`): the first
tries a full-sharing `GENERIC_READ` open of `install/FILE`, the second opens
it without `FILE_SHARE_DELETE` and holds it until the updater exits. Both
run the instant the trigger is seen, *before* the suspend (the `firefox.exe`
commit -> discard window is < 1 ms). `--stray-before` starts the stray on
`ffprofile/` before the updater (waits for its stamp), so the updater's
callback lock fails (10 attempts, "continuing without exclusive access") and
the stray lives through the update; alone it takes the no-stray path
(`straybefore-iter<N>`), with `--pause-at` only with a G12 action.

G15 (S6, `scanner.rs`): `--scanner <ms>` starts `scanner::Scanner` (a
`ReadDirectoryChangesW` thread on `install/`, recursive) just before the
updater spawn, in `launch_during_update_inner` (so every non-staged path:
stray modes, `--no-stray`, `--pause-at`, `--kill-at-discard`); it opens each
created / renamed-to file `GENERIC_READ` + `FILE_SHARE_READ` for `<ms>` and
stops when the updater process exits. The wrapper collects it
(`ScannerInfo::correlate` matches update.log failure lines to the handles
held in that log second) into `Outcome.scanner`: report + `scanner.txt`.
Not with `--staged`, `--chain`, `--lock-test`, `--interrupt-test`, `--windbgx`.
G17: `--scanner-share read|rw|rwd` (share mode; `rw` = the updater can still
write but not rename/delete a held file) and `--scanner-retry <ms>` (retry
err 32 opens, i.e. scan once the writer closes the file), both in
`scanner::ScanSpec`.
Most opens fail with 32 (the updater still has its new files open for
write); the one that lands, on a `.moz-draft` between its create and
reopen, fails DRAFT with `failed: 63` (G15).

G2 (`logscan.rs`): a successful restore logs nothing, so the log signature is
a `FINISH <ADD|PATCH|REMOVEFILE> FILE` with no `EXECUTE ... FILE` before it and
no `backup_restore: backup file doesn't exist: FILE.moz-backup` before the
*next* `FINISH` (not "anywhere after": D7c's later `FINISH REMOVEFILE
firefox.exe` logs "doesn't exist" after the restore). Checked on every sweep
attempt (report, `profile-status.txt`, `stale-backup.txt`) and by
`--scan-logs`; calibrated on the D-phase snapshots (G2). G13-run
refinement: a `rename_file` failure for FILE in that window (destination not
removable and not moved by `remove_on_reboot`, or `FILE.moz-backup` not
renamable: a pre-fix updater and a running `firefox.exe`) is a *failed*
restore, listed apart (`LogScan::failed_restores`, `NOTRESTD` in
`--scan-logs`) and not a hit. H7-run: an updater with the B1 fix logs
`backup_restore: not restoring a backup that this run did not create:
FILE.moz-backup` instead of restoring; that is a refused restore
(`LogScan::refused_restores`, `REFUSED` in `--scan-logs`), not a hit. H5-run addition (M13, forward-order
swap): in a failed session, an *executed* `FINISH REMOVEFILE FILE.moz-backup`
whose restore worked, followed by an executed `FINISH ... FILE` whose restore
worked, is a hit too (`Hit::via` names the `REMOVEFILE` line): a pre-fix
updater's forward-order `Finish` put the stale backup back over this run's
backup of FILE and then restored it. H6-run exclusion (M17): not when
FILE's action was executed before the `remove`'s `EXECUTE` (a complete MAR's
precomplete `REMOVEFILE firefox.exe` ahead of MC's line, whose reverse
`FINISH` comes after the `remove`'s): the backup moved was this run's own.
Also from H6-run (M19): `--pause-at commit:FILE --hold-draft` before a
new binary is only a note on a re-written MAR (`--manifest-variant` /
`--apply-*`), and a stray that cannot start at the pause because
`firefox.exe` is absent (a complete MAR's precomplete `REMOVEFILE` moved it
to its backup) is recorded (`PauseInfo::stray_start_error`), not an error.

I1 (S5, disk full): `--install-root <DIR>` (`updater::set_install_root`,
`install_path(run_dir)` / `install_parent`) puts an attempt's `install\`
(and `--staged`'s `install.bak\`) in `<DIR>\<run>\`; `patch\`, profiles and
records stay in `work\<run>\`. The path must be real and canonical (the
updater's `IsValidFullPath` / `PathContainsInvalidLinks` refuse a junction),
so `bring_install_home` moves (same volume) or copies back (other volume) the
tree before the snapshot rename, deletes `<DIR>\<run>\` (and `<DIR>` at the
end if the run created it and it is empty: `RemoveIfEmpty`) and records it in
`install-root.txt`; `--relaunch-check` runs before, on `<DIR>`. Sweep only
(not `--lock-test`/`--interrupt-test`/`--swap-test`/`--classify`/...).
`--fill-to FILE` (needs `--install-root`, not `--staged`/`--chain`): after
staging and planting, `plant_filler` creates `<DIR>\<run>\fill-to.filler`
(`set_len`) so that the free space = the bytes written before FILE + half of
FILE (`FillSpec` from `fill_spec` in main.rs: callback copy
`firefox.exe.moz-callback`, every decompressed `updating\<N>.patch` written in
PREPARE, then each patch/add action's TO size before FILE, cluster-rounded);
it refuses with the budget (before the sweep with an estimate, again after
staging) when the free space is below the bytes written before FILE.
`fill-to.txt` has the budget. Test volumes: `Z:`
(495 MB), `Y:` (1.5 GB). Partials write all their patches
decompressed first (344 MB for 156.0b5 -> 157.0b1), so on `Z:` a partial
fails in PREPARE (`failed: 70`, WRITE_ERROR_EXTRACT), a complete in
`xul.dll`'s DRAFT. The budget misses ~0.3-0.5 MB (NTFS metadata), so a
small FILE needs `--fill-slack <BYTES>` (I2b-run, signed, K/M; `FillSpec.slack`
added to the free space left). A pre-fix complete rollback can delete
`firefox.exe` (bug 1661556): `--relaunch-check` then gives `NO-EXE`
(`RelaunchVerdict::NoExe`) and `--verify` "cannot start" (`StartupCheck::NoExe`);
a `firefox.exe` that Windows refuses to start (I3-run: os error 14001, its
CRT DLLs deleted) is "cannot start" too (`StartupCheck::SpawnFailed`).
SR-O10: a startup message box other than the lockout's (the platform-version
check of an exe/xul mismatch, D7's tree; "Couldn't load XPCOM") followed by
an exit before any window, no `crashreporter.exe`, is `NO-START` with the box
text in every path (`updater::no_start_box`: `StartupCheck::NoStart`,
`RelaunchVerdict::NoStart` for `--relaunch-check` / `--relaunch`,
`StepVerdict::NoStart` for `--session-seq` / `--session-relaunch`, callback
`NO-START (message box)`, VM scripts `NO-START (message box)`); `CRASHED`
stays for a non-zero exit without a box (G18's silent 0xC0000005, bug
1681745's `ErrorLoadingSheet`) or `crashreporter.exe`.

H1 (phase H, modified MARs): `--manifest-variant MR1|MRA|MG|MC|MCL`
(`ManifestVariant`, lines generated from the MAR's own manifest; MRA/MG
partial only, MC/MCL complete only, MCL = MC + its own `--apply-first
dependentlibs.list --apply-last xul.dll,browser/omni.ja,omni.ja,firefox.exe`),
`--manifest-insert-after-type LINE` and `--manifest-file PATH` edit
`updatev3.manifest` (order: file, reorder, force-fail, then the variant's and
the explicit lines right after `type`, `insert_after_type`) and rewrite the
MAR with `mar::rewrite_mar_manifest` into `work/mars/<stem>-<tag>-<hash12>.mar`
(the legacy `--apply-*` / `--force-fail-*`-only rewrites still go to
`downloads/`); `<snapshot>/updatev3.manifest.txt` is saved for every rewritten
MAR. They need `--custom-updater` or `--expect-signature-failure`: the M0
negative control (stock updater, implies `--delays 0 --no-stray`;
`signature_control` passes on `failed: 19` = CERT_VERIFY_ERROR, no
PREPARE/DRAFT/EXECUTE/FINISH line, tree sha256-identical to FROM, no
residue; `signature-control.txt`; exit 0 iff all pass).
`--custom-updater-inplace` (complete only) builds `work/inplace-base-<from>/`
(the FROM base with the custom `updater.exe`) and swaps the in-memory FROM
reference's `updater.exe` hash for the custom build's, so a rollback that
restores it is at-FROM; the updater then runs as `install\updater.exe`
(`env::UpdaterSource::CustomInPlace`). The classifier ignores
`update_telemetry.json` (157+ updaters, bug 2063316) and
`updater-custom.exe`, though it only ever judges reference-tree paths.

J1 (phase J, MAR-only fix): `--manifest-variant MX` (partial; `mx_edit` +
`MX_PAIR` / `MX_CLEANUP` in main.rs) replaces firefox.exe's genuine line in
place by P `add-if-not "firefox.exe.moz-backup" "firefox.exe"` + A `add-if
"firefox.exe.moz-backup" "firefox.exe "` (trailing-space alias: writes
`firefox.exe`, backup `firefox.exe .moz-backup`) and inserts C0/C1 (`remove`
of both backup names) after `type`; entries `firefox.exe` / `firefox.exe `
(TO exe) go in via `rewrite_mar_manifest`'s `extra_entries`. `MXC` = the same
on a complete MAR with `type "partial"`; `MXCK` keeps `type` and replaces the
`precomplete` entry (`replace_entries`) with TO's minus `remove
"firefox.exe"`, and the in-memory TO reference's `precomplete` hash follows
(not with `--chain`). The in-place edit runs before `--force-fail-*`, which
matches by Win32 identity (`logscan::win_ident`: trailing spaces/dots) so
`--force-fail-after firefox.exe` lands after the pair.
`--from-precomplete-no-exe` (X21) stages FROM with that precomplete
(`work/precomplete-base-<from>/`, FROM hash swapped). `--stale-alias-backup
FILE[=SRC]` plants L (`"FILE "` in `stale_backups`). Alias awareness: the
report quotes residue names with a space (`BACKUP` / new `DRAFT` lines,
`Outcome.drafts`); `BackupFate::Replaced` (O19: the backup name holds other
content); `logscan.rs` parses `EXECUTE`/`FINISH` with trailing spaces kept
(`log_msg_raw`), keys backups/executed/swap by the logged name and reports
hits by identity (`Hit::logged`); `backup_creating_actions` decides
`add-if`/`add-if-not`/`patch-if` on the Prepare-time tree (FROM + planted)
and runs the precomplete pass only for `type "complete"`. With `--chain`,
step 1 may run `--custom-updater` + `--manifest-variant` (`--chain same` then
needs `--chain-custom-updater`); `--chain-manifest-variant` accepts MX/MXC.

There is **no test suite**. Verification is empirical: a run either produces a
`DAMAGED` tree (success) or does not (the race is timing-dependent — re-run or
raise `--iterations`). `--verify` launches `firefox.exe` from a damaged tree and
reports whether it fails to start. With `--relaunch-check` the target is a
`LOCKOUT` instead (exit 0 if at least one was reproduced).

A lockout relaunch shows a **real, visible message box** ("This profile was
last used with a newer version...") even under `--headless`; the harness
detects and closes it itself. Do not click it.

## Runtime prerequisites (beyond a Rust/MSVC toolchain)

- Must run on Windows — it spawns `firefox.exe`/`updater.exe` and uses Win32 APIs
  (`windows-sys` crate) for process management.
- Network access to `ftp.mozilla.org` (the only host contacted).
- `xz2` builds bundled liblzma, so a C compiler (MSVC) must be present. liblzma is
  required, not optional: Firefox MARs use the x86 BCJ filter that pure-Rust xz
  decoders don't handle.

## Architecture

Twenty-one modules; `main.rs` orchestrates the pipeline and the others are the
building blocks.

- **`main.rs`** — CLI parsing (hand-rolled, no clap), `Config`, and the
  `run()` pipeline: prepare assets (download+extract *both* the from and to
  complete MARs, fingerprint both trees) → sweep delays × iterations
  (**serial** — one attempt at a time; the DAMAGED outcome is a filesystem-timing
  race whose window and the hold/settle constants in `updater.rs` are tuned for a
  single attempt running alone, so overlapping attempts contend for CPU/disk,
  slew the updater's backup phase off the window, and suppress the repro. Each
  attempt owns a distinct `work/<run>/` tree. The sweep runs to completion) →
  **every attempt is kept**: `work/<run>/` is renamed to
  `work/<run>-<STATE>[-AHEAD][-LOCKOUT]/` (first free name; `-2`, `-3`, ... if
  taken, never overwriting) with its `patch/` directory (`update.mar`,
  `update.status`, `update.log`), profiles and a `profile-status.txt`; a
  `DAMAGED` tree also gets `install/file-status.txt` (per-file sha256 status:
  matches-neither first, then at-FROM / at-TARGET / identical-in-both /
  missing, then O12's `RESIDUE` sections: leftover `*.moz-backup` /
  `*.moz-draft`, listed in `TreeReport::backups` / `drafts`, not judged) and
  optionally `--verify`. `TreeState::Damaged` is the classic
  reproduction target; with `--relaunch-check` it is a `LOCKOUT`. `--swap-test`
  (D0, race-free lockout control in `work/swap/`) and the diagnostic
  `--profile-status` / `--relaunch <run>` also live here. `--classify
  <dir>` runs the same content classifier against any existing tree, prints the
  report (with `BACKUP` / `DRAFT` residue lines), writes `file-status.txt`
  into it, and stops (handy for re-inspecting a
  preserved snapshot without a race). Note: `--classify` still runs the full
  prepare phase (downloads + extraction) to build the reference trees it
  classifies against.
- **`mozilla.rs`** — release and nightly MAR download URLs (release, beta
  and ESR: version+platform-keyed, ESR versions spelled as the archive does,
  `153.3.0esr`; `release_channel` picks the MAR channel, `app_version` the
  `application.ini` Version the prepare check expects, TO side optionally from
  `candidates/<to>-candidates/build<N>/` with `--candidates <N>`; nightly: build-ID+version+platform-keyed, the partial named after the TO version, directory
  derived from the build ID timestamp) and the `ureq` downloader (writes `.part`
  then renames; skips existing non-empty files).
- **`mar.rs`** — minimal MAR-format reader. `build_signed_base()` extracts a
  complete MAR into an install tree and writes `update-settings.ini`. Each MAR
  entry is an independent `.xz` stream decompressed via `xz2`/liblzma. Used for
  *both* the from base and the to reference tree.
- **`manifest.rs`** — the ground-truth detector. `Manifest` is a
  `rel-path -> {size, sha256}` fingerprint of an install tree (cached to a
  `.tsv` beside `install-base/`). `Manifest::classify(to, tree, verify_unchanged)`
  judges every file of `tree` against the from/to references: at-TO (updated),
  at-FROM (stale), identical-in-both (unchanged), matches-neither
  (corrupt/truncated), or missing. A `TreeReport` is clean-updated /
  clean-rolledback / **damaged**, and `write_summary()` renders the per-file
  breakdown. Resolution is size-first, hashing only on a size tie, so it is
  cheap; `verify_unchanged` additionally re-hashes the identical-in-both files
  (off in the hot sweep, on when a summary is written so its "verified on disk"
  claim is real).
- **`logscan.rs`** — pure (file reads only) update.log signature detector
  for a restored stale `.moz-backup` (G2, rule above): `scan_text` /
  `scan_file` -> `LogScan` (hits, `firefox.exe` first, and the failure phase),
  `collect_logs` for `--scan-logs` (files, or directories searched for
  `*update.log`, `*update-elevated.log` and `UpdateLogs\*.log`: the elevated
  and Maintenance Service updater logs, I4, `is_update_log`); staged
  sessions (WORKING != INSTALLATION DIRECTORY) are skipped, sessions reset at `PATCH DIRECTORY`. Also owns `log_msg`
  (timestamp strip), used by `updater.rs`. Every `Outcome` carries a `log_scan`.
- **`env.rs`** — G3 environment record: `Environment::probe` (one
  `powershell -NoProfile` call for `Get-MpComputerStatus` + the updater's
  version resource, `TokenElevation`, `sc.exe query MozillaMaintenance`,
  staging, updater path/sha256/stock-or-custom; each piece "unknown" on
  failure). `main.rs` prints its one-line `summary()` at the start of a run
  and re-probes to write `environment.txt` into every attempt (SR-O21: plus
  the Glean upload mode, `faked` / `real`).
- **`scanner.rs`** — G15 `--scanner <ms>` (G17: `ScanSpec` share mode +
  err-32 retry): `Scanner::start` / `set_updater`
  / `finish` -> `ScannerInfo` (every open with its Win32 result and hold
  time, and the update.log failure lines with the scanner handles open in
  their second).
- **`profile.rs`** — pure (file reads only) profile verdict. `Stamp` parses
  `<profile>/compatibility.ini` `LastVersion`; `ExpectedStamps` derives the
  FROM/TO stamps from the reference trees' `application.ini`/`platform.ini`;
  `ProfileReport` combines the stamp with which `firefox.exe`/`xul.dll` are on
  disk into `AHEAD` (stamp major > installed major: the downgrade dialog) /
  `NOT-AHEAD` / `NO-STAMP`.
- **`session.rs`** — pure (file reads only, plus the `--mozlz4` debug
  writes) session-store reader (SR-B1): `mozlz4_decode` / `mozlz4_encode`
  (`mozLz40\0`, `u32` LE size, one LZ4 block, `lz4_flex`), `summarize` ->
  `SessionSummary` (version, windows, tab URLs = `entries[index - 1].url`,
  closed counts, `session.*`, `lastSessionState`), `ProfileSessions` (the
  `clean` / `recovery` / `recoveryBackup` / `cleanBackup` files and every
  `upgrade.jsonlz4-*`, `sessionCheckpoints.json`, the four session prefs of
  `prefs.js` and `user.js` shown apart, `Invalidprefs.js`), `load_pick`
  (first loadable file of the load order, the upgrade backup only if
  `latestBuildID` names it), `orphans`, and `SeedVerdict` (`IN <key>...`,
  `key(last)` = only in its `lastSessionState`, `key(closed)` = only in its
  recently closed tabs / windows (SR0-run: where a clean deferred launch
  keeps the previous session), `key(interstitial)` = only in the crashed
  session an `about:sessionrestore` tab carries (`formdata.id.sessionData`,
  SR7-run) / `HIDDEN` / `LOST` / `NO-SEED`; seeded URLs by path `/bug1681745-repro/session/`, expected set
  from `session-seed.txt` else the largest seen). `--session-report`.
- **`session_launch.rs`** — SR-B2: `session_launch(install, profile, urls,
  exit, visible, label, extra_args)`, a launch built like
  `relaunch_on_profile_ui` (`--wait-for-browser` or `--headless`,
  `--new-instance --profile`, `MOZ_NO_REMOTE=1`, message boxes closed, then
  `kill_firefox_in` + `cleanup_firefox_registrations`) with the marker URLs
  on the command line (one tab each). "Settled" = every expected marker hit
  (`updater::marker_hits`, path `/bug1681745-repro/session/<run>/<i>`, page
  title `seed <i>`) or 20 s. `SessionExit::Clean` = `WM_CLOSE` to the
  `MozillaWindowClass` windows 2 s after the first `recovery.jsonlz4` write
  (a close during startup hung in shutdown), 45 s for the exit (SR-O1: was 30 s);
  `KillAfterWrite` = `kill_tree` once `recovery.jsonlz4` holds the URLs;
  `Wait(d)`; SR-O17 `CloseAfter(d)` (`close<secs>`: `WM_CLOSE` `d` after the
  start, or the adopted callback's first sight, then as `Clean`). `SESSION_USER_JS` (appended to `user.js`: 2 s save interval also
  when idle, `restore_on_demand` off, no close/quit prompts, chrome console +
  SessionStore debug log on stdout, first-run pages off) never holds a pref
  under test; `ensure_session_user_js` also runs SR-O21's
  `updater::ensure_glean_pref`. Console in `<profile's parent>/console-<label>.txt`.
  `--session-launch` (`session_launch_test`) is the acceptance driver.
  SR-B3: `expect` (the URLs whose hits settle the launch, a seed's for a
  URL-less launch; once settled without them, `Clean` / `KillAfterWrite` act
  on any recovery write), the downgrade window recorded and closed
  (`lockout()`). Session marker pages are served `Cache-Control: no-store`:
  a restored tab otherwise loads from the HTTP cache and never hits.
  SR2-run `--drop-window-geometry` (`set_drop_window_geometry`,
  `drop_main_window`): the `main-window` entry of `xulstore.json` removed
  before every session launch, recorded in its render (SR-O5 stall cascade).
  SR-O18: `WindowGeometry` (`geometry` in `SessionLaunch` / `AdoptPre`,
  `StraySession`, read at the spawn after any drop): the `main-window`
  entry the launch read and whether it is sized (`width` + `height`: the
  early blank window), a line in every launch record.
  SR-O9: `set_purge_next` (`MOZ_PURGE_CACHES=1` for the next launch only,
  taken at its start) and `CachePurge` in every `SessionLaunch` (`cache`):
  requested, inherited from the harness's environment, the
  `.startup-incomplete` canary before the launch, and `compatibility.ini`
  rewritten by it (Firefox's `WriteVersion` runs only in the cache
  invalidation branch); `short()` = `purge` / `purge(env)` / `ff-purged` /
  `kept`.
  SR-O8: `StartupProgress` in every `SessionLaunch` (`startup`) and
  `StraySession`, a `delayed startup:` line: the console's SessionStore
  log (`initSession`, `sessionstore-windows-restored`, the first `onClose,`
  / `onQuitApplicationGranted`) and the rewritten `sessionCheckpoints.json`.
  `stalled()` = a browser window (not the Troubleshoot Mode prompt), ended
  by the harness (`WM_CLOSE` / kill), no `initSession` before the shutdown
  (SR-O5: the first window never painted); `StepVerdict::Stalled`
  (`STALLED`, before NOT-RESTORED / DEGRADED, so a stall is never counted
  as one; also `--session-relaunch`), a seed check, a flag on the stray's
  line. Debugging `--stall-check <PATH>...` = the console rule on old
  snapshots. `--drop-window-geometry` stays opt-in (SR-O8 decision).
  SR-O13: `StartupProgress` also parses the restore itself (`initSession
  willRestore:`, `restoreWindow, will restore N tabs`, `createTabsFor
  SessionRestore returned`, `restore_threw` = another SessionStore line
  first: the synchronous `#restoreWindow` threw, SR3's mixes), a `restore
  (SR-O13):` line; `restore_unfinished()` = a restore with tabs, not thrown,
  still creating them, or no `sessionstore-windows-restored` before the
  shutdown, or it < `SLOW_MARGIN_MS` (5 s) before the harness's action.
  `SessionLaunch::slow()` (not every seeded hit, and that, or a finished
  restore of >= the expected tabs on a starved host: `HostLoad` mean >=
  `STARVED_BUSY_PCT` 90 % up to the harness's action) ->
  `StepVerdict::Slow` (`SLOW`, after STALLED, never NOT-RESTORED /
  DEGRADED), a flag on the stray's line (unfinished rule only); every
  launch records `HostLoad` (`HostSampler`, `GetSystemTimes` once a second
  in `drive`'s loop), a `host CPU` line, quoted in SLOW's text. `--stall-check`
  has a `restore` column (console only, no hits).
  SR-O7: every launch is followed by a `launch_tree::LaunchTree` (windows
  and message boxes searched in its pids, its restart processes killed with
  the tree, the launch ends when they exit and `exit` is theirs) and
  records `CrashTracking` (the restart prediction from `prefs.js` and
  `parent.lock`, a `startup-crash tracking` line with the observed outcome)
  and the Troubleshoot Mode prompt (`TroubleshootPrompt`: UIA text,
  automatic vs requested, closed at once = its cancel = quit, or
  `+click=Open` continues into Troubleshoot Mode; `Refresh Firefox` refused
  on the host); `troubleshoot()` -> `StepVerdict::Troubleshoot`
  (`TROUBLESHOOT`, after LOCKOUT / NO-START, never `EXITED`), a seed check.
  SR-O12: the poll loop and record are `drive` (a `LaunchRoot`: the spawned
  `Child`, or a process adopted by pid); `adopt_launch` drives the updater's
  visible callback (`--callback-visible`) as a `Clean` launch with the
  seed's URLs as `expect` (`session::read_seed_urls`), from an `AdoptPre`
  taken at its first sight (geometry drop, `CrashTracking`, canary, start
  times), its launcher ignored as a restart (`LaunchTree::ignore`).
- **`launch_tree.rs`** — SR-O7: `LaunchTree` (a session launch's processes
  across a Firefox restart: the automatic Troubleshoot Mode restart is
  browser -> launcher' -> browser', `WinLaunchChild` without inherited
  handles, so no console and no descendant of a live launch process; every
  `firefox.exe` of the install image created after the launch that is not
  `-contentproc`, not `--backgroundtask` and not the launched process's own
  child is adopted, command line via `NtQueryInformationProcess`, exit code
  kept) and `CrashTracking` / `CrashPrediction` (`TrackStartupCrashBegin`'s
  inputs: `toolkit.startup.last_success` / `recent_crashes` /
  `max_resumed_crashes`, `parent.lock` mtime, 10 s buffer, 6 h).
  SR-O15: `Follow` (the same for the other launch paths:
  `relaunch_on_profile_ui`, `verify_startup`, the SR-D2 stray's
  `end_stray`; `prepare` before the spawn, `poll` / `root_exited` / `done`,
  the prompt recorded and closed = quit when visible, a headless predicted
  restart killed `HEADLESS_PROMPT_GRACE` (5 s) after it, `finish` ->
  `FollowRecord`: `troubleshoot()`, `render()`) and `--startup-crashes <N>`
  (`plant_startup_crashes`: `recent_crashes` N, `last_success` 1 h ago,
  `parent.lock` mtime 60 s ago, before each of those launches; N >= 3
  restarts). Install paths are made absolute (`--relaunch work/<run>`).
- **`hang.rs`** — SR-O1: `capture` (called by `session_launch::drive` and
  `stray_session::end_stray` when a `Clean` / `close` launch is still
  running 15 s after `WM_CLOSE` (`HANG_CAPTURE_AFTER`; normal exits take
  < 10 s), without killing it: the kill stays at `CLOSE_TIMEOUT` = 45 s and
  the CLEAN-THEN-KILLED rule is checked at the kill): every process of the
  tree (kind from the command line, threads, CPU used over 1 s; the process
  object: signaled / exit code / `DELETING` flag, and its threads' states
  and wait reasons from `SystemProcessInformation`), every top-level window (hidden ones
  too), `sessionCheckpoints.json` (CrashMonitor's topics in order: the last
  shutdown phase reached), the console's shutdown warnings and tail, and a
  minidump per process (`MiniDumpWriteDump`, stacks + data segments +
  referenced memory + handles; browser and launcher first, no new dump
  after 20 s; a `MiniDumpNormal` retry) into `<run>/hang-<label>/` (`hang-stray/`), `hang.txt`, a
  `hang capture (SR-O1):` line in the launch's report. Reading a dump (by
  hand, the harness contacts no symbol server): `cdb -z <dmp> -y
  "srv*<cache>*https://symbols.mozilla.org/;srv*<cache>*https://msdl.microsoft.com/download/symbols"
  -c "~0kn 45; q"` (cdb from the Windows SDK Debuggers; xul.pdb ~1.5 min
  the first time); the nsTerminator phase table is `x
  xul!*sShutdownSteps*` then `dd <address> L14` (phase / ticks pairs, -1 =
  not reached) and `gHeartbeat` x 100 ms = time in the current phase.
  SR-O1 result: the natural "hangs" (~1 % of visible clean exits) are a
  30 s Glean stall in `XPCOMShutdown`: FOG's shutdown blocks the main thread
  in `glean_core::uploader_shutdown` (`recv_timeout(30 s)`) while the
  `glean.upload` thread waits in `viaduct::Client::send_sync` for a
  viaduct-necko upload that needs the main thread; Firefox then exits 0 by
  itself ~30.5 s after `WM_CLOSE`, the ping left in
  `datareporting/glean/pending_pings/`.
- **`session_seq.rs`** — SR-B3: `seed_profile` (fresh session profile,
  `prefs.js` before the first launch: `browser.startup.page` and FROM's
  `homepage_override.mstone` / `.buildID` so a later URL-less launch does not
  take the new-profile branch, `SEED_MSTONE_NOTE`; then a visible FROM launch
  with the marker URLs, `Clean` or `KillAfterWrite`; SR2-run:
  `--resume-session-once` writes `resume_session_once = true` into `prefs.js`
  *after* the seed's exit, as a "Restart to update" quit leaves it (set
  before, the seed's own `initSession` cleared it; `SeedInfo.prefs_after`);
  `SeedInfo` = `session-seed.txt`), reusable by the
  sweep (SR-D1); `SeqStep` (`<tree>:<exit>[+<mod>...]`, `StepTree` /
  `StepMod`), `StepVerdict`
  (launch outcome first, then the seed's hits), `copy_session_files` (session
  files, `prefs.js`, checkpoints, `compatibility.ini`, SR-O18 `xulstore.json`), and
  `session_seq` (`--session-seq`, `work/[<tag>-]session-<n>/`, first free n).
  SR-C1: `StepTree::Mix` (the `--mix` tree), `+nopage` (`NoPage`:
  `set_pref_line` writes `browser.startup.page = 1` into `prefs.js`, the
  value found is put back after the exit; Firefox itself drops a pref equal
  to its default from `prefs.js`) and `+strip` (`strip_session_files`: files
  with an mtime from the launch on, except `previous.jsonlz4` /
  `upgrade.jsonlz4-*`, SessionWriter's move / copy of the previous session,
  lose `lastSessionState` and the seeded `_closedTabs` / `_closedWindows` /
  `closedGroups` / `savedGroups` tabs; re-encoded, mtime kept, re-read to
  check). `session_launch`'s `final_write_then_killed` (CLEAN-THEN-KILLED:
  a `Clean` exit killed 45 s (was 30 s) after `WM_CLOSE` with `sessionstore.jsonlz4`
  and a complete `sessionCheckpoints.json` from this launch) counts as clean
  (`clean_exit_ok`) for the seed. SR-O14 `+pref=<NAME>=<VALUE>` (`SeqStep.prefs`, `parse_step_pref`,
  written by `set_pref_line` before the launch, kept). SR-O16 `+safe`
  (`StepMod::Safe`: `-safe-mode` on the command line = Shift held, the
  requested Troubleshoot Mode prompt closed = quit unless `+click=Open`). SR-O9 `+purge` (`StepMod::Purge`,
  `session_launch::set_purge_next`), the summary's `cache` column.
- **`session_sweep.rs`** — SR-D1, the seeded sweep (`--seed-session`
  without `--session-seq`): `seed_attempt` (`seed_profile` on the attempt's
  staged `install\`, listed before and after; `SweepSeed`, classified by the
  caller), called through `updater::SeedHook` from
  `launch_during_update_inner` once the tree is staged and `ffprofile/`
  exists, before `--hold` / planting / the updater; `SweepSession` (points =
  `SessionPoint`: the SR-B1 report and the SR6 `prefs.js` checks, flags
  `PAGE-CHANGED` vs the seeded value and `PREFS.JS-SHRANK` vs the previous
  point, after the seed / the updater / a `--chain` / the `--relaunch-check`
  relaunch; the seed's marker requests during the update) and
  `--session-relaunch` (`RelaunchKind`, `SessionRelaunch`: `ffprofile/`
  copied to `ffprofile-session-<kind>/`, `tree` = `install\`, `to` / `from`
  = a reference copy in `<run>/repair-<kind>/`, deleted afterwards, `from`
  with `--allow-downgrade` when the copy is AHEAD of FROM; visible, `Clean`,
  `StepVerdict`; SR-O9 `--session-relaunch-purge`: `MOZ_PURGE_CACHES=1`
  for each, `SessionRelaunch.purge`, the summary's `cache` column);
  `render` = `session-status.txt` (SR-O3: with `--callback-profile same`
  the callback's record, `SweepSession.callback`, before the "after the
  updater" point). SR-E1 `--seed-from
  <DIR>` (also for `--session-seq`): `session_seq::SeedSource` (`Fresh` /
  `From`), `seed_from_source`, `carry_seed` (DIR copied to `ffprofile/`
  without `parent.lock`, `repoint_pkcs11`: NSS's absolute `configdir` set to the copy; `parse_seed_record` on DIR's parent's (else DIR's)
  `session-seed.txt`: URLs, marker port, FROM, seeded prefs; no launch,
  `SeedOrigin::Carried` / `CarriedSeed`: stamp vs this run's FROM, warnings)
  and `write_seed_records` (`session-seed.txt` = the original record, so
  SR-B1 and the pause stray read its URLs; `seed-from.txt` = the carry);
  marker hits are matched on the seed's run prefix (`SeedInfo::path_prefix`),
  and `run()` binds the seed's port when no `--marker-port` is given
  (`seed_record_port`).
- **`stray_session.rs`** — SR-D2, the `--pause-at` stray's session:
  `--stray-exit kill-after-write|close` (`updater::StrayExit::session_end`
  -> `StrayEnd`) and `--stray-visible` (`stray_session_command`:
  `--wait-for-browser` or `--headless`, `--new-instance --profile`,
  `MOZ_NO_REMOTE`, console `<run>/console-stray.txt`); `end_stray` (called
  with the updater still suspended, after the stamp wait) waits for a
  `recovery.jsonlz4` written after the launch (holding the seed's URLs, any
  write from 20 s, 30 s timeout; SR5-run `--stray-write-any`,
  `set_write_any`: the first write whatever it holds, for a carried
  session without the seed), then kills the tree or `WM_CLOSE`s its
  browser windows 2 s later (45 s exit wait, SR-O1; SR-O11: killed at 45 s after
  a complete final write = CLEAN-THEN-KILLED, `final_write_then_killed` by
  `session_launch::final_write_done_since`, the SR-C1 rule, and
  `clean_exit_ok`; SR-O15: a Troubleshoot Mode restart followed by the
  `launch_tree::Follow` made at the stray's spawn, the prompt closed = quit,
  `TROUBLESHOOT` in its summary); `StraySession` (timings,
  write-to-kill delay, files, `latestBuildID`, upgrade backups written,
  marker hits, `follow`) in `PauseInfo.stray_session`, `stray-session.txt`,
  `session-status.txt` (point "after the stray", from the
  `session-after-stray/` copy).
- **`mix.rs`** — SR-C1 `--mix FILE,...`: `expand` (`binaries` = every file
  whose FROM and TO fingerprints differ, except `omni.ja` / `browser/omni.ja`;
  names matched case-insensitively against the manifests) and `build_mix`
  (`work/mix-<from>-<to>-<hash8>/install`: FROM copy, each file copied from
  TO or deleted if TO has none; classified by `manifest::classify`,
  `file-status.txt`, `mix.txt` written last as the completion marker; reused
  when `mix.txt` exists and the tree still classifies as the mix). Built
  before the diagnostics, with the pristine manifests.
- **`profile_root.rs`** — SR-E2 `--profile-root <DIR>` / `--fill-profile
  <BYTES|free=BYTES>` (`--session-seq` only): `ProfileVolume` (`prepare`:
  `<DIR>\<run>\`, a leftover removed; `profile()` = its `ffprofile`;
  `plant` = `fill-profile.filler` after the seed, `set_len`; `point` = free
  space at a named point; `bring_home` via `updater::bring_dir_home`, shared
  with `--install-root`'s `bring_install_home`; `render` =
  `profile-root.txt`), `write_failure_lines` / `render_write_failures` (console
  lines of failed writes: `SessionWriter.write, Caught exception`,
  `NS_ERROR_FILE_NO_DEVICE_SPACE`, ...). `session_launch::set_console_dir`
  keeps the consoles in `work\<run>\` (a full volume would lose them).
  SR6b-run: `StepFill` (step mods `+free=` / `+hold=` / `+unfill`, applied
  by `session_seq` through `session_launch::set_pre_spawn`, a hook run just
  before the spawn, after the harness's own profile edits), `set_free` /
  `unfill`, `Hold` (a thread polling `GetDiskFreeSpaceExW` every ~0.2 ms and
  resizing the filler to keep the target; `HoldStats` = min / max free,
  bytes Firefox wrote / freed, starved polls). `session_seq` also logs per
  step whether `prefs.js` was rewritten and leftover `*.tmp` / `prefs*.js`,
  and `--seed-pad` (`SeedPad`, `pad_seed_files`: key `bug1681745-repro-pad`,
  xorshift base64 text, in `global` or at the top level of the seed's
  clean / recovery / recoveryBackup files).
- **`uia.rs`** — SR-F1, UI Automation clicks in Gecko windows (no Win32
  child controls): `ClickSpec` (`parse`: the name plus aliases, `Quit` /
  `Exit` / `accept` = the downgrade window's `Exit`, `extra1` / `create` =
  `Create New Profile`; `guard`: that one refused unless `BUG1681745_VM=1`,
  it writes the real `%APPDATA%\Mozilla\Firefox\profiles.ini`),
  `click_button` (a Windows PowerShell child: `AutomationElement.FromHandle`,
  every descendant Button, retried until the wanted one is there and
  enabled, `CLICK_TIMEOUT` 20 s, then `InvokePattern.Invoke()`; `Click` =
  buttons found, the one clicked, `observe_after`: window closed / title
  change), `SESSIONRESTORE_TITLE`, and `set_relaunch_click` for
  `--relaunch-click` (`relaunch_on_profile_ui`, `Relaunch.click`).
  `session_launch(.., click)`: the downgrade window's button instead of its
  `WM_CLOSE` (`WM_CLOSE` still if the click fails or the window stays 10 s),
  or the button of an `about:sessionrestore` browser window (title `Restore
  Session ...`), once; `--session-seq`'s `+click=<NAME>` (`SeqStep.click`).
  SR-O16: `+click=Open+click=<NAME>` (`ClickSpec::with_then`,
  `SessionLaunch.then_click`): the second button in the Troubleshoot Mode
  browser's `about:sessionrestore`, only after a working `Open`.
- **`update_lock.rs`** — SR-O6: **no harness-launched Firefox can check for,
  download, stage or apply an application update.** `hold(install)` takes
  Firefox's per-install update mutex (`parent.lock`, no sharing, in
  `%ProgramData%\Mozilla-1de4eec8-...\updates\<hash>\`; hash = the
  `TaskBarIDs` registry cache, else `city_hash64` of the UTF-16 path) and
  keeps it until the guard drops (refcounted, per process); without it
  `UpdateService` refuses the check, `#asyncInit` and staging. Held by every
  sweep attempt (main loop, until the snapshot rename, and
  `launch_during_update_inner` / `chain_step2` / `interrupt_update`: stray,
  callback, seed) and by `relaunch_on_profile_ui`, `verify_startup`,
  `stamp_profile`, `session_launch`; a pending update found there is
  deleted, an update root it created is removed. Nothing is written into the
  install tree (152+ updaters read `distribution/policies.json`) or the
  profile. Debugging `--update-lock-check [<INSTALL>...]`: computed hashes vs
  the registry's `TaskBarIDs`, and each path's update root.
- **`crash_report.rs`** — SR-O22 / SR-O23: **no harness crash reaches
  Mozilla, and no harness crash reporter touches the developer's crash
  data.** A main-process crash starts `crashreporter.exe` (the crashing
  Firefox's environment), which moves the dump into `UAppData\Crash
  Reports\pending\` and sends its Glean `crash` ping first thing, from the
  store in `Crash Reports\glean\`; Firefox's `CrashManager` also runs
  `crashreporter.exe --send-ping` and `--ping-cleanup` (57 s after
  startup: uploads every pending ping of that store), no pref turns them
  off. `apply_env` (from `main`, before any child; not for the read-only
  modes; an error stops the harness): `MOZ_AUTOMATION=1` (148+ clients,
  the `crashping` crate: no uploader, Glean's default `HttpUploader` fakes
  a 200, the ping is deleted; in Firefox: the launcher waits for the
  browser, ASRouter `skip_in_tests` messages skipped, FOG pings tagged),
  `MOZ_CRASHREPORTER_URL` = a dead loopback URL (no report submission),
  SR-O23's isolated user data directory: `USERPROFILE` / `APPDATA` /
  `LOCALAPPDATA` in `work\crash-home\` (Firefox's `UAppData` is
  `SHGetKnownFolderPath(FOLDERID_RoamingAppData)`, which expands
  `%USERPROFILE%` with the process's environment; `check_redirect` refuses
  a redirected AppData folder), so every harness `crashreporter.exe` works
  on `work\crash-home\AppData\Roaming\Mozilla\Firefox\Crash Reports\`
  (its own Glean store, `pending\`, `submit.log`): a faked cleanup can no
  longer discard the developer's own pending crash pings; and `CURL_HOME` =
  `work\crash-home\` (`.curlrc` / `_curlrc`: proxy `127.0.0.1:9`), so the
  ESR 140 client, which has no test switch and uploads with `curl.exe`,
  fails to connect and its ping stays pending in the isolated store.
  `check_trees` refuses 141-147 FROM / TO / `--chain-mar` /
  `--chain-next` TO2 trees (their client uploads through `firefox.exe
  --backgroundtask crashreporterNetworkBackend` first, no lever); SR-O24
  `check_install` (`application.ini` Version, else `platform.ini`
  Milestone, neither = let through) does the same on the tree of every
  quiescent-tree launch (`session_launch`, `relaunch_on_profile_ui`,
  `verify_startup`, `stamp_profile`; up front for `--relaunch <run>` and
  `--session-seq <dir>:` steps). `host_env` gives the harness's PowerShell children the
  real directories back. Not `MOZ_DISABLE_NONLOCAL_CONNECTIONS`: Firefox
  `MOZ_CRASH`es on a refused HTTP channel. `client_kind` reads a
  `crashreporter.exe` command line (`launch_tree::command_line_of`): only
  `crashreporter.exe <dump>` (or `--memtest`, or unreadable) is a crash;
  `updater::teardown_in` / `kill_firefox_in` kill `--ping-cleanup` /
  `--send-ping` / `--analyze` helpers without counting them (printed;
  `SessionLaunch.crash_helpers`). `contain_pending` (from
  `kill_firefox_in` when it found a crash client, and `--cleanup`) moves
  harness crash reports into `work\crash-reports\` (`index.txt`; copy +
  delete across volumes): every report of the isolated `pending\`, and
  those of the real one from before SR-O23 (`.extra` `ProfileDirectory`
  under `work\` or a `user.js` with SR-O21's pref). `--crash-upload` = none
  of it; `environment.txt` / `Environment:` say `crash ping=faked,
  isolated|faked|REAL`.
- **`docs/sr-vm/`** (PowerShell, not Rust) — SR1-prep, the SR1 / SR8 VM
  scripts: `Prepare-SrPayload.ps1` (host),
  `SrCommon.ps1` (dot-sourced: the guard `BUG1681745_VM=1` + VM model,
  `installs.ini` / `profiles.ini` discovery, window watching, UI Automation
  clicks as `uia.rs`, `Invoke-SrLaunch`: a launch with no profile argument,
  `launches\<label>.txt`), `Serve-Markers.ps1` (the session markers as
  `marker_body`, `markers.log` with the requesting pid), `Install-Firefox.ps1`
  (full installers, uninstall), `Set-InstallTree.ps1` (a payload tree over the
  install: the lockout's TO / FROM swap, SR8's D7 tree), `Start-Firefox.ps1`,
  `Seed-DefaultProfile.ps1` (the default profile seeded, `session-seed.txt` in
  `SeedInfo`'s layout), `Invoke-Stray.ps1` (the D1 stray in place: headless,
  no profile argument, killed at the stamp), `Collect-SrState.ps1`
  (`collect\<step>\`, read by `--session-report`). `-DryRunRoot <dir under
  work\>` runs them on the host with a fake profile root and explicit
  `--profile` (never Create New Profile / Refresh).
- **`updater.rs`** — the core of the repro. `launch_during_update()` stages the
  pending update, starts `updater.exe` non-staged/in-place
  (`updater.exe 3 <patch> <install> <install> first 0`; by default it
  additionally passes `<install> <firefox.exe>` as callback args, matching the
  real update flow — `--no-callback` omits them),
  launches `firefox.exe --headless` mid-update to race the file locks, then
  classifies the resulting tree **by content** (`manifest::classify`, *not*
  `update.status`) into `Updated` / `RollbackOk` / `UpdatedDirty` / `Damaged`.
  `verify_startup()` (`--verify`, `--interrupt-test`'s test 1) re-launches
  Firefox from a damaged tree to observe the failure: a startup error
  MessageBox (shown even under `--headless`) is closed and its text printed,
  so the exit code is reported instead of a hang (F2-run); SR-O15: a
  Troubleshoot Mode restart is followed (`launch_tree::Follow`),
  `StartupCheck::Troubleshoot` (inconclusive; interrupt test 1 FAIL). Firefox teardown is two-phase, both using native Win32 APIs
  (`windows-sys`): first `kill_tree` terminates the Firefox process tree by PID
  (enumerates the process tree via `CreateToolhelp32Snapshot` and terminates each
  descendant), then `kill_firefox_in` runs a belt-and-suspenders cleanup scoped
  to the attempt's own install dir by querying each `firefox.exe` process's full
  image path via `QueryFullProcessImageNameW` — so it only kills browsers
  launched from this attempt's tree (including the callback-launched instance),
  never an unrelated one. `kill_tree` waits (5 s) for the terminated processes
  to exit, and `rename_retry` (snapshot rename) first reaps every process whose
  image is under `work/<run>\` (`reap_processes_in`: kept stray, content
  processes, updater; 10 s), retries 10 s and names survivors (O6). The
  callback is forwarded `--headless --new-instance --profile <run>/cbprofile`
  (or `ffprofile` with `--callback-profile same`) so it never touches the developer's real profiles.
  Every harness profile's `user.js` (`HARNESS_USER_JS`: no update, no
  restart / login registration, no default-browser check, no legacy
  telemetry) also gets SR-O21's `telemetry.fog.test.localhost_port = -1`
  (`ensure_glean_pref`, also before every session launch and relaunch, so
  on older runs' profiles): FOG fakes every Glean upload, no request to
  Mozilla, and SR-O20's 30 s shutdown stall cannot happen; `--glean-upload`
  writes 0 instead (real uploads, the stall back). Crash pings sent by
  `crashreporter.exe` are `crash_report.rs`'s (SR-O22 / SR-O23). Downgrade additions:
  `StampWatch` (when the stray stamped the profile, i.e. `compatibility.ini`
  appeared or, SR-D1 on a seeded profile, its stamp / mtime changed; O11: also the
  natural-race stray's `spawn()` result and early exit, `StrayInfo` in
  `Outcome.stray`: a stray that did not run is named in the report, and
  `profile-status.txt` always has its `stray:` line), `relaunch_on_profile()`
  (`LOCKOUT` / `STARTED` / `CRASHED` / `NO-START` / `EXITED` / `NO-EXE` /
  `TROUBLESHOOT`, SR-O15: followed across the restart by
  `launch_tree::Follow`, `Relaunch.follow`; `relaunch_on_profile_ui()`
  with `--relaunch-visible`: no `--headless`, `--wait-for-browser` so the
  launcher keeps the tree, the Gecko downgrade window found by
  `find_moz_windows_in`, its text via UI Automation, closed = Exit),
  `CallbackWatch` (`--callback-profile same`: the updater's direct
  `firefox.exe` children and the browsers they start, their message boxes
  and exits, waited for before the teardown (15 s; one still running then
  is killed by it: `CallbackInfo.killed`, verdict `STARTED (still running
  after the settle, killed by the teardown)`, SR-O3; SR-O12
  `--callback-visible`: forwarded without `--headless`, `SESSION_USER_JS`
  added, `MOZ_LOG=raw,sync,Dump:5` + `MOZ_LOG_FILE=<run>/callback-log%PID`
  in the updater's environment (`WinLaunchChild` inherits no handles, so no
  stdout), `drive_visible` finds the browser (the launcher's non
  `-contentproc` child) and runs `session_launch::adopt_launch` in `settle`,
  `merge_callback_log` -> `console-callback.txt`, `CallbackInfo.session` /
  `verdict_text()` `VISIBLE <StepVerdict>`; SR-O17 `--callback-exit <EXIT>`,
  `set_callback_exit` -> `adopt_launch(.., exit, ..)`: `close<secs>` /
  `wait<secs>` / `kill` instead of `Clean`, named in the verdict line); O13 `--callback-remote`:
  `stray_command` / `remote_env`, the loopback `marker()` URL with the
  requesting pid, `remote_servers`, `stray-console.txt`), `suspend_process()` /
  `resume_process()` for `--pause-at` (freeze the updater, launch the stray,
  resume), the `--hold` file handle, and `DraftOplock` (`--pause-at
  commit:FILE` / `--hold-draft`: an RH oplock on `FILE.moz-draft` whose break
  is the pause point). Phase F: `Injections` (`--stale-backup` planted
  `StaleBackup`s, `--block-draft` held draft), planted by
  `launch_during_update` after staging, and `InjectionReport` (failure phase,
  `BackupFate` per planted backup) filled in after the updater exits.
  G7/G8: `KillAtDiscard`/`KillInfo` (`--kill-at-discard`) and
  `chain_step2()` / `corrupt_installed()` (`--chain` steps 2 and 3). G10:
  `run_staged()` / `StagedInfo` (`--staged`). I1: `install_path()` /
  `bring_install_home()` (`--install-root`), `FillSpec` / `FillInfo` /
  `volume_space()` (`--fill-to`).

### Four non-obvious design decisions (read these before "fixing" them)

1. **The signed base comes from the complete MAR, not `target.zip`.** The partial
   MAR patches Authenticode `.sig` files that exist only in the *signed* released
   tree. The Taskcluster `target.zip` is the *unsigned* CI artifact and lacks
   those, so the partial can't apply against it. `mar.rs` reconstructs the exact
   signed tree from the complete MAR instead (verified by `xul.dll.sig` presence).
   Do not switch the harness to `target.zip`.

2. **The damage is a real filesystem race, driven by timing.** By default the
   updater is invoked with callback args (matching the real update flow,
   wait-pid `0`). The updater then holds the FROM `firefox.exe` without
   `FILE_SHARE_READ` (the callback lock; it follows the file to
   `firefox.exe.moz-backup`), so a Firefox launched mid-update fails to spawn
   (error 32, report `stray: NOT started`, O11) until the new `firefox.exe` is
   written. On 152.0.6 -> 153.0 that is just before `dxcompiler.dll`, so the
   adaptive-mode stray starts and races the remaining renames freely, and the
   race reproduces reliably. Every partial from 155 on patches `firefox.exe`
   last, so there a natural-race stray never runs with the callback (O26).
   `--no-callback` omits the callback args (no lock), which is not the real
   update flow.
   The `DAMAGED` outcome only occurs when Firefox holds a non-image file open
   during the updater's backup-rename phase. In adaptive mode the harness
   launches Firefox when `dxcompiler.dll` has been patched — early enough in the
   EXECUTE sequence that critical files (`omni.ja`, `dependentlibs.list`) have
   not yet been renamed. Timing constants in `updater.rs`
   (post-launch 1500 ms hold, 800 ms settle, 120 s updater timeout) are tuned to
   this window.

3. **Classification is by content, never by `update.status`.** The updater's own
   status line only says whether it *thinks* it finished; a tree it reports as
   `succeeded` can still be mixed-version (new binaries, old `omni.ja`) or hold a
   truncated file (the "couldn't load XPCOM" dialog). So the harness fingerprints
   the exact signed from and to trees and classifies the result against both
   (`manifest.rs`). This is why prepare downloads a *second* complete MAR (the to
   version) and why `install-base/` holds two trees plus their `.tsv` manifests.
   Do not revert to a status- or diff-against-pristine-only check — it misses
   `succeeded`-but-broken trees.

4. **Signed updaters are failed with `--hold`, and relaunch precedes the
   rename.** `--force-fail-*` rewrites the MAR, which breaks its signature and
   needs an unsigned-MAR `--custom-updater` (none exists for 156/157). `--hold`
   instead keeps a manifest target open without `FILE_SHARE_DELETE`, so the
   stock signed updater's backup rename fails (`failed: 7`) and it rolls back:
   the same mechanism a stray Firefox triggers. For post-fix updaters,
   `--hold-draft` applies the same idea to a `.moz-draft` at its EXECUTE
   commit (see D1 above). The `--relaunch-check` relaunch
   runs *before* `work/<run>` is renamed to its snapshot, because the stamp's
   `LastPlatformDir` records the install path; relaunching from a renamed
   path would not test the same profile/install pairing.

## Runtime layout (all git-ignored)

```
downloads/                     complete (from + to) + partial MARs
install-base/firefox-<from>/   pristine signed "from" build (release mode)
install-base/firefox-<to>/     pristine signed "to" reference build (release mode)
install-base/firefox-<to>-build<N>/  same, from a release candidate (--candidates N;
                               its MARs are cached as downloads/firefox-<to>-build<N>.complete.mar
                               and firefox-<from>-<to>-build<N>.partial.mar)
install-base/firefox-nightly-<buildid>/  pristine signed nightly build (nightly mode)
install-base/firefox-*.manifest.tsv   size+sha256 fingerprints of each base (cached)
work/<run>/                    per-attempt install/ + patch/ + ffprofile/ (stray's
                               profile) + cbprofile/ (callback's), while running
work/[<tag>-]<run>-<STATE>[-AHEAD][-LOCKOUT][-N]/  snapshot of every attempt (--tag prefix, O10; STATE =
                               UPDATED / UPDATED-DIRTY / ROLLBACK / DAMAGED; -N =
                               -2, -3, ... when the name is taken), with patch/
                               (update.mar, update.status, update.log) and
                               profile-status.txt; DAMAGED adds install/file-status.txt;
                               --stale-backup/--block-draft/--corrupt-source add stale-backup.txt;
                               --scanner adds scanner.txt (G15);
                               --install-root adds install-root.txt, --fill-to fill-to.txt (I1);
                               every snapshot has environment.txt (G3);
                               --kill-at-discard adds kill-at-discard.txt;
                               --chain adds step1/ + step2/ [+ step3/] (update.log,
                               update.status, profile-status.txt, ...) and chain.txt;
                               --staged adds stage/ (staging update.log/.status) and staged.txt;
                               a rewritten MAR adds updatev3.manifest.txt (H1);
                               --expect-signature-failure adds signature-control.txt;
                               --seed-session (SR-D1) adds session-seed.txt, session-seed/,
                               session-after-updater/ (session files, prefs.js, checkpoints, xulstore.json),
                               console-seed-*.txt, session-status.txt, and with
                               --session-relaunch ffprofile-session-<kind>/ + console-session-<kind>.txt
                               (repair-<kind>/ exists only during the relaunch);
                               --stray-exit kill-after-write|close (SR-D2) adds stray-session.txt,
                               session-after-stray/ and console-stray.txt;
                               --callback-visible (SR-O12) adds console-callback.txt;
                               --seed-from (SR-E1) instead of the seed: seed-from.txt, session-seed.txt
                               (the original record), session-seed/ (the copied profile's files)
work/mars/                     MARs rewritten by --manifest-variant / --manifest-insert-after-type /
                               --manifest-file (H1)
work/inplace-base-<from>/      --custom-updater-inplace: FROM base with the custom updater.exe
work/swap/                     --swap-test tree, profile, swap-test.txt and
                               environment.txt (also written into work/interrupt*/
                               and the lock-test snapshot)
work/relaunch-probe/           --relaunch profile copy
work/[<tag>-]session-launch/   --session-launch (SR-B2): install/ (FROM copy), profile-<i>-<exit>/,
                               console-<i>-<exit>.txt, session-launch.txt, environment.txt
                               (any run dir: hang-<label>/ = SR-O1 capture of a launch still
                               running 15 s after WM_CLOSE: hang.txt + one minidump per process)
work/[<tag>-]session-<n>/      --seed-session + --session-seq (SR-B3; n = first free): install/ (the
                               last step's tree), ffprofile/, seed/ + step<N>/ (session files, prefs.js,
                               sessionCheckpoints.json, compatibility.ini, xulstore.json), console-*.txt,
                               session-seed.txt, session-status.txt, environment.txt;
                               +nopage adds step<N>/nopage/prefs.before.js, prefs.after-launch.js (SR-C1);
                               --seed-from (SR-E1): ffprofile/ copied, seed-from.txt, session-seed.txt copied;
                               --profile-root (SR-E2): profile-root.txt, ffprofile/ back from <DIR>\<run>\
work/mix-<from>-<to>-<hash8>/  --mix (SR-C1): install/ (FROM + the listed files from TO),
                               file-status.txt, mix.txt (reused across runs)
work/crash-reports/            harness crash reports moved out of Crash Reports\pending\ (work\crash-home\'s; before
                               SR-O23 the real %APPDATA%\Mozilla\Firefox\ one; <id>.dmp / .extra / ..., index.txt; SR-O22)
work/crash-home/               SR-O23: USERPROFILE of every harness child (AppData\Roaming\Mozilla\Firefox\ = Firefox's
                               UAppData: Crash Reports\ with the harness's own Glean store, submit.log), .curlrc / _curlrc
work/sr-payload/               SR1-prep payload (Prepare-SrPayload.ps1), copied into the VM as C:\sr
work/sr-vm/<variant>/          SR1 / SR8 results copied back from the VM (collect\<step>\, launches\,
                               markers.log, session-seed.txt)
work/sr-dryrun/                -DryRunRoot of the VM scripts on the host (fxroot\, install\, collect\)
```

Every attempt survives as a snapshot, so `work/` grows with each sweep (~420 MB
each; `--trim` keeps ~40 MB for routine ones); delete old snapshots by hand. Older installs may still have an unversioned
`install-base/firefox/` (pre-A1 FROM base), now unused.

`build_signed_base()` and `download()` both cache: they skip work if the output
already looks complete. Delete `install-base/` or `downloads/` to force a refetch.

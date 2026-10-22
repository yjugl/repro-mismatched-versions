# bug1681745-repro

A minimal, self-contained Rust harness that leaves a Firefox install in a
**mixed-version state** via a partial-update race, on **Windows**
(win64, win32, win64-aarch64 via `--platform`). The
mixed-version install tree can exercise various mismatched-version failures.

It downloads genuine Mozilla release assets, applies a partial MAR the way
Firefox's own `updater.exe` does, and drives the launch-during-update file-lock
race that can leave the install tree with binaries and `omni.ja` from **two
different versions**. By default it goes from **152.0.6 → 153.0**.

The short IDs used throughout (D1, G7, O26, SR-O5, ...) are explained in
[TEST_IDS.md](TEST_IDS.md).

## Prerequisites

- Windows. The harness launches `firefox.exe`/`updater.exe` and uses Win32 APIs
  for process management (no `taskkill` or `powershell` dependency).
- A Rust toolchain (`cargo`), stable. Building `xz2` compiles the bundled
  liblzma, so a C compiler must be available (the MSVC toolchain on Windows).
- Network access to `ftp.mozilla.org` (the only host contacted).

## Usage

```powershell
cargo run --release
```

Common options:

```powershell
# Different version pair
cargo run --release -- --from 152.0.6 --to 153.0

# TO from a release candidate (candidates/157.0-candidates/build1/) before it
# reaches releases/; cached as firefox-157.0-build1.* / install-base/firefox-157.0-build1/
cargo run --release -- --from 156.0.1 --to 157.0 --candidates 1

# ESR pair (MAR channel firefox-mozilla-esr; versions as archive.mozilla.org
# names them: 153.0esr, 153.3.0esr, 140.17.0esr)
cargo run --release -- --from 153.3.0esr --to 153.4.0esr --candidates 3 --prepare-only

# Only fetch + extract the assets, then stop
cargo run --release -- --prepare-only

# Hit the race harder, and auto-launch Firefox from the damaged tree to check startup
cargo run --release -- --iterations 5 --verify

# Custom launch-delay sweep (milliseconds)
cargo run --release -- --delays 0,1000,4000,8000

# Prefix every attempt's work/<run> name (and snapshot) with a tag:
# work/o10-adaptive-iter1-<STATE>, work/o10-adaptive-iter2-<STATE>
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 2 --no-stray --tag o10

# Content-classify an existing DAMAGED tree (no race, just the report)
cargo run --release -- --classify work/<run>-DAMAGED

# Different platform (default: win64)
cargo run --release -- --platform win32
```

Run `cargo run --release -- --help` for the full list.

## What it does

1. **Build the signed "from" tree.** Download the release **complete MAR** and
   extract it in-process — parse the MAR index and xz-decompress every entry —
   yielding the exact signed release tree, then write `update-settings.ini`.
2. **Download the partial MAR** from the releases server, e.g.
   `https://ftp.mozilla.org/pub/firefox/releases/153.0/update/win64/en-US/firefox-152.0.6-153.0.partial.mar`
   (with `--candidates <N>`, the partial and the TO complete MAR come from
   `candidates/<to>-candidates/build<N>/update/...` instead).
3. **Build the "to" reference tree.** Download a second complete MAR (the target
   version) and extract it the same way, then fingerprint both trees
   (size + SHA-256 per file, cached to `.manifest.tsv` files). These two
   references are the ground truth for content-based classification — the harness
   never trusts `update.status` alone, because a tree the updater reports as
   `succeeded` can still be mixed-version.
4. **Sweep launch-during-update.** For each delay × iteration: copy the pristine
   signed tree, stage `patch/update.mar` + `patch/update.status = pending` +
   `install/updating/`, start `updater.exe`, launch `firefox.exe` mid-update, wait
   for the updater, kill Firefox, then classify the tree **by content** against
   both references as
   `UPDATED` / `ROLLBACK-OK` / `UPDATED-DIRTY` / `DAMAGED`. Every attempt is
   kept as a snapshot, `work/<run>-<STATE>/`.
5. **On DAMAGED**, the snapshot is `work/<run>-DAMAGED/`. With
   `--verify`, `firefox.exe` is launched headless from it: a healthy build stays
   running, whereas the mixed-version tree exits early with a non-zero code
   (some mismatched-version failure), which is reported. A startup error
   message box (for example "Platform version ... is not compatible") appears
   even under `--headless`; the harness prints its text and closes it, then
   reports the exit code. A tree without `firefox.exe`, or whose `firefox.exe`
   Windows refuses to start (os error 14001 when its CRT DLLs are gone), is
   reported as "cannot start"; a startup message box followed by an exit is
   reported as `NO-START` with the box text, the label every launch path uses.

The `DAMAGED` outcome is a timing-dependent race and is the rarest of the four
(`UPDATED` / `ROLLBACK-OK` / `UPDATED-DIRTY` / `DAMAGED`). The rename phase where it can happen runs ~6–10 s after the updater starts, so
launch delays in that band land Firefox in the window. Catching it usually takes
several iterations. Raise `--iterations` and/or
focus `--delays` on that band, e.g.:

```powershell
cargo run --release -- --delays 6000,7000,8000,9000 --iterations 8 --verify
```

## Layout produced at runtime (all git-ignored)

```
downloads/                     complete MARs (from + to) + partial MAR
install-base/firefox-<from>/   pristine signed "from" build (extracted complete MAR)
install-base/firefox-<to>/     pristine signed "to" reference build
install-base/firefox-*.manifest.tsv   size+sha256 fingerprints (cached)
work/<run>/                    per-attempt install/ + patch/ + ffprofile/ + cbprofile/
work/<run>-<STATE>[-AHEAD][-LOCKOUT]/  snapshot of every attempt (a -2, -3, ...
                               suffix is added if the name is taken): install/,
                               patch/ (update.mar, update.status, update.log),
                               profiles and profile-status.txt; DAMAGED trees
                               also get install/file-status.txt; every
                               snapshot gets environment.txt (Defender state,
                               elevation, maintenance service, staging, updater
                               path/sha256/version)
work/swap/                     --swap-test working tree (+ environment.txt)
work/mars/                     MARs rewritten by --manifest-variant /
                               --manifest-insert-after-type / --manifest-file
```

## Reproducing the failure manually

After a DAMAGED tree is produced:

```powershell
& "work\<run>-DAMAGED\install\firefox.exe" --new-instance --profile "$env:TEMP\ff-repro-test"
```

Firefox will not start normally from a mixed-version tree.

## Profile downgrade tests

An extension
reproduces the Windows sequences that leave a profile stamped by a **newer**
Firefox major than the installed one, which shows the "You've launched an older
version of Firefox" dialog. The main case is a Firefox launched mid-update that
stamps the profile N+1, followed by a clean rollback to N. The target tests are
D0-D4:

```powershell
# D0: positive control, no race (TO stamps a profile, FROM relaunched on it)
cargo run --release -- --swap-test

# Deterministic stray: freeze the updater once both new binaries are on disk,
# let the stray stamp N+1, kill it, force a rollback with --hold, relaunch
cargo run --release -- --iterations 1 --pause-at new-binaries --stray-exit kill --hold dependentlibs.list --relaunch-check

# D3/D4: natural race, post-fix and pre-fix updater, tallied by
# tree state x profile verdict x relaunch verdict
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 20 --relaunch-check --split-dirty
cargo run --release -- --delays 0 --iterations 20 --relaunch-check --split-dirty
```

Each attempt reports a profile verdict (`AHEAD` / `NOT-AHEAD` / `NO-STAMP`) and,
with `--relaunch-check`, a relaunch verdict (`LOCKOUT` / `STARTED` / `CRASHED` /
`NO-START` / `EXITED` / `NO-EXE`; `NO-START` = a startup message box such as
"Platform version ... is not compatible", then an exit, reported with its text). A lockout relaunch shows a real, visible message box even under
`--headless`; the harness closes it itself, so don't click it.

The report also says whether the stray actually ran (`stray: NOT started`,
`EXITED on its own`, or running). With the callback args (the default) the
updater holds `firefox.exe` without read sharing until it has written the new
one, so a stray launched before that cannot start (error 32). Every partial
from 155 on patches `firefox.exe` last, so on those pairs the natural-race
stray does not run at all (O11/O26); `--no-callback` lifts the lock.

Status: the deterministic lockout works on 152.0.6 -> 153.0 (pre-fix updater)
and on 156.0b5 -> 157.0b1 (post-fix updater, D1/D2a). Partials from 155 on end
with `firefox.exe`, so the post-fix case uses the complete MAR. The updater is
blocked inside the `browser/omni.ja` draft commit by an oplock
(`--pause-at commit:FILE`), and that commit is made to fail (`--hold-draft`):

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check
```

### Stale `.moz-backup` restored by a rollback (D7/D8)

A failed update can leave `FILE.moz-backup` files behind (the pre-fix rollback
cannot restore in-use files). If a later update fails, even in the post-fix
DRAFT phase before any installed file is touched, its rollback runs
`backup_restore` for every action and renames such a stale backup over the
current file. `--stale-backup FILE[=SRC]` plants one before the updater starts,
and `--block-draft FILE` makes a post-fix updater fail in DRAFT (a held,
pre-existing `FILE.moz-draft`):

```powershell
# D7: post-fix, DRAFT failure; firefox.exe ends up as the stale 152 exe
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 3 --no-stray --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe --block-draft xul.dll.sig --verify
# D8: pre-fix, EXECUTE failure on the first instruction (before firefox.exe)
cargo run --release -- --delays 0 --iterations 3 --no-stray --stale-backup firefox.exe --hold xul.dll.sig --verify
```

The report says whether each planted backup was `restored`, `discarded` or
`left`, also written to `<snapshot>\stale-backup.txt`.

`--corrupt-source FILE` is a more realistic trigger for partial MARs: it flips
one byte of the installed `patch` target FILE, so the updater's source CRC
check fails (`failed: 4`), in DRAFT for post-fix updaters and in EXECUTE
(before FILE's backup) for pre-fix ones. The flipped file is reported as
`INJECTED` and judged as at-FROM, so a clean rollback stays `ROLLBACK`.

A successful restore logs nothing, so the evidence in `update.log` is an
absence: a `FINISH <ADD|PATCH|REMOVEFILE> FILE` line with no `EXECUTE` line for
FILE before it, and no `backup_restore: backup file doesn't exist:
FILE.moz-backup` line before the next `FINISH`. A second form comes from a
MAR line `remove "FILE.moz-backup"` applied by a 155 or older updater, whose
rollback runs in manifest order: the `remove`'s `FINISH REMOVEFILE
FILE.moz-backup` restores the stale backup over the one this run made of
FILE, then FILE's own (executed) `FINISH` restores it; this is flagged when
both restores logged no failure. Every sweep attempt is checked
for this signature (report, `profile-status.txt`, `stale-backup.txt`), and
`--scan-logs` applies it to any `update.log`, for example one attached to a bug
report, without downloading anything:

```powershell
# Files, or directories searched recursively for *update.log, *update-elevated.log
# and UpdateLogs\*.log (elevated / Maintenance Service updater); exit 0 if any hit
cargo run --release -- --scan-logs path\to\update.log work
```

If the rename of the backup over FILE fails in that window (a pre-fix updater
cannot replace a running `firefox.exe`), the backup was there but is still
there: that is reported as a failed restore (`NOTRESTD`), not a hit. An
updater with the B1 fix (H7-run) logs `backup_restore: not restoring a backup
that this run did not create: FILE.moz-backup` instead: a refused restore
(`REFUSED`), not a hit either.

### The callback lock (S7)

The updater normally holds `firefox.exe` open (renamed with it to
`firefox.exe.moz-backup`) so nothing else can use it during the update.
`--probe-open FILE` and `--hold-at-trigger FILE`, with `--pause-at`, act on
`install\FILE` the moment the pause point is reached, instead of launching a
stray: the first tries a fully shared read open and reports the result, the
second holds FILE open without `FILE_SHARE_DELETE` until the updater exits.
`--stray-before` starts the stray before the updater, so the updater cannot
take its lock (it gives up after 10 attempts and continues):

```powershell
# With the lock: the probe gets a sharing violation (error 32)
cargo run --release -- --from 156.0b5 --to 157.0b1 --iterations 3 --pause-at firefox.exe --probe-open firefox.exe.moz-backup
# Without it, a handle on the backup through the final cleanup: the backup is left
cargo run --release -- --from 156.0b5 --to 157.0b1 --iterations 3 --stray-before --pause-at firefox.exe --hold-at-trigger firefox.exe.moz-backup
```

### A security-software-like scanner (S6)

`--scanner <MS>` runs a thread that watches `install\` recursively
(`ReadDirectoryChangesW`) from just before the updater starts until it exits,
opens every created or renamed file with `GENERIC_READ` and
`FILE_SHARE_READ` only, and holds each handle MS milliseconds. The opens
follow the change notification, so they are asynchronous, unlike a real
minifilter scanner. The report counts the opens (held, or failed by Win32
error) and lists the `update.log` failure lines that name a file the scanner
held during that line's second; `<snapshot>\scanner.txt` has every open and
every failure line.

`--scanner-share rw` adds `FILE_SHARE_WRITE` (the updater can still write a
held file, but not rename or delete it; `rwd` also adds `FILE_SHARE_DELETE`,
a non-conflicting control), and `--scanner-retry <MS>` retries an open that
fails with a sharing violation for up to MS, so each file is scanned as soon
as the writer closes it, like an on-close scanner:

```powershell
# No stray: the scanner is the only thing interfering with the update
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --scanner 50
# On-close scanner without FILE_SHARE_DELETE (G17): draft commits fail in EXECUTE
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --scanner 1000 --scanner-share rw --scanner-retry 5000
```

### The real UI (S10)

Two options look at what a user would see instead of the headless message
box. `--callback-profile same` points the updater's own callback (the
Firefox it restarts after the update) at the stray's profile; the harness
then watches that callback from the updater's start, waits for it to end
(up to 15 s, before a kept stray is killed), closes its message box and
reports `DOWNGRADE BLOCK` / `PROFILE LOCKED` / .... `--relaunch-visible`
runs the `--relaunch-check` (or `--relaunch <RUN>`) relaunch without
`--headless`: the downgrade window ("You've launched an older version of
Firefox", a Gecko `MozillaDialogClass` window) is found on the process tree,
its text read through UI Automation and closed by the harness (= Exit, never
"Create New Profile"). Visible Firefox windows appear on the desktop; don't
click them.

```powershell
# D1 with the callback on the stray's profile (D2a: --stray-exit keep)
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check --callback-profile same
# D1, relaunched with the real UI
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --iterations 3 --pause-at commit:browser/omni.ja --stray-exit kill --hold-draft --relaunch-check --relaunch-visible
```

### Killed during cleanup, then a second update (S2)

`--kill-at-discard FILE` kills `updater.exe` inside its final cleanup
(`Finish` after a successful update), just before it deletes
`FILE.moz-backup`: an oplock on the backup is broken by that delete, and the
updater is terminated instead of acknowledging it. The tree is then all at TO
with the old backups of FILE and every later action left behind (K1 =
`xul.dll`: four backups; K2 = `firefox.exe`: one; `first` for a complete MAR).
Report and `<snapshot>\kill-at-discard.txt` compare them with the prediction.

`--chain same|complete` (or `--chain-mar <TO>-<TO2>`) continues from there as a
user would: the tree's Firefox runs once on the profile (stamping TO), then a
second update runs with the installed, now TO, updater: the same MAR again,
the TO complete MAR, or the partial to the next version (judged against a
third reference tree). `--block-draft` and `--corrupt-source` then apply to
the second update. Both steps get tree, profile and `--relaunch-check`
verdicts; `<snapshot>\step1\` and `step2\` keep each step's `update.log`,
`update.status` and `profile-status.txt`, and `chain.txt` both reports:

On the release pair (`156.0.1 -> 157.0`) such trees do not show the dialog:
the 156.0.1 `firefox.exe` crashes silently at startup (0xC0000005, no crash
report) with the 157.0 `mozglue.dll`, whose `ModuleLoadInfo` grew in 157.0b3
(bug 2057112, G18). The beta pair
(157.0b1) predates that change and reaches the version checks. The ESR
dot releases that carry it crash the same way (O22: 153.3.0esr -> 153.4.0esr
K1, 140.16.0esr -> 140.17.0esr with `--kill-at-discard firefox.exe`).

```powershell
# K1, then the same partial again: the retry fails in DRAFT and its rollback
# restores the four 156 backups next to 157 files (DAMAGED, AHEAD, LOCKOUT)
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain same --iterations 1 --relaunch-check
# K1, then 157.0b1 -> 157.0b2 with a DRAFT failure
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain-mar 157.0b1-157.0b2 --block-draft xul.dll --iterations 1 --relaunch-check
```

With `--chain`, `--staged` makes step 2 a staged update (see below; step 1
stays the killed non-staged one), and `--chain-next <TO>-<TO2>` adds a step 3
after `--chain same|complete`: the partial to the next version, non-staged,
with the installed updater, judged like `--chain-mar`'s step 2. The failure
triggers then apply to step 3; its records go to `<snapshot>\step3\`. This is
S2 (d), the complete fallback staged and then the next update failing:

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain complete --staged --chain-next 157.0b1-157.0b2 --block-draft xul.dll.sig --iterations 1 --relaunch-check
```

`--chain-custom-updater <PATH>` runs step 2 with an unsigned-MAR updater
build (copied in as `updater-custom.exe`) instead of the installed one, and
`--chain-manifest-variant <V>` gives step 2's (genuine) MAR a
`--manifest-variant` edit, saved as `<snapshot>\step2\updatev3.manifest.txt`
(not with `--chain-next` or `--staged`). This is M9, the retry with a
fixed MAR:

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll --chain same --chain-custom-updater UPDATER_BINARIES_NO_VERIF/157.0/updater.exe --chain-manifest-variant MR1 --iterations 3 --relaunch-check
```

### Staged updates

`--staged` runs a staged update the way Firefox does on Windows: first the
staging call (`updater.exe 3 <patch> <install> <install>\updated first -1`,
no callback), which copies the install to `updated\` and applies the MAR
there (status `applied`), then the replace request (`... first 0/replace
<install> <install>\firefox.exe <callback args>`), which renames `install` to
`install.bak`, moves `install.bak\updated` to `install` and deletes
`install.bak`. The report (and `<snapshot>\staged.txt`) classifies
`updated\` after staging against the TO tree, lists its `.moz-backup` /
`.moz-draft` files, and classifies the install after the swap. Staging's
`update.log` and `update.status` are kept in `<snapshot>\stage\`.
`--stale-backup` and `--corrupt-source` act on the staging step. Staged
sessions skip DRAFT and create no backups, so `--block-draft` is refused:

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --staged --iterations 1 --split-dirty
```

### Modified MARs (phase H)

`--manifest-variant <MR1|MRA|MG|MC|MCL>` (phase J adds MX/MXC/MXCK, below), `--manifest-insert-after-type
"<line>"` (repeatable) and `--manifest-file <path>` rewrite the MAR's
`updatev3.manifest` (the M variants): MR1 inserts `remove
"firefox.exe.moz-backup"` right after the `type` line, MG `rmdir
"firefox.exe.moz-backup/"` (partials), MRA/MC a `remove "<path>.moz-backup"`
for every patch/add/remove target (firefox.exe first; MRA for partials, MC
for complete MARs), and MCL is MC with firefox.exe last. The rewritten MAR
goes to `work\mars\`, the manifest used to `<snapshot>\updatev3.manifest.txt`.
Its signature is no longer valid, so these options need `--custom-updater`
(an updater built to accept unsigned MARs; `--custom-updater-inplace` copies
it over `install\updater.exe` for complete MARs, the real in-place
invocation). The one exception is the negative control, which checks that the
stock updater refuses the MAR (`failed: 19`, CERT_VERIFY_ERROR) and leaves the
tree byte-identical to FROM (`<snapshot>\signature-control.txt`, exit 0 if
every attempt passes):

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --manifest-variant MR1 --expect-signature-failure --iterations 1
```

### A MAR-only fix: `firefox.exe` through a per-run slot (phase J)

`--manifest-variant MX` (partials) replaces firefox.exe's `patch` line with a
pair of conditional adds, `add-if-not "firefox.exe.moz-backup" "firefox.exe"`
(P) and `add-if "firefox.exe.moz-backup" "firefox.exe "` (A), and inserts
`remove "firefox.exe.moz-backup"` / `remove "firefox.exe .moz-backup"` after
`type`. Win32 strips the trailing space, so A writes `firefox.exe`, but its
backup is `firefox.exe .moz-backup`: a stale `firefox.exe.moz-backup` (S) makes
the updater use A, and no action that runs can then restore S. The MAR gets
two new entries holding the TO exe (`firefox.exe`, `firefox.exe `). `MXC` is
the same for a complete MAR with `type "partial"` (no FROM precomplete pass);
`MXCK` keeps `type` and ships a TO `precomplete` without `remove
"firefox.exe"` (`--from-precomplete-no-exe` stages a FROM install that already
has one). `--stale-alias-backup FILE[=SRC]` plants the alias backup
`FILE .moz-backup` (L). The classifier, the stale-backup fates, the G2 log
detector and `--kill-at-discard` know the alias. With `--chain`, step 1 may
run `--custom-updater` on a variant, and `--chain-manifest-variant` accepts
MX/MXC.

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --manifest-variant MX --custom-updater UPDATER_BINARIES_NO_VERIF/156.0.1/updater.exe --delays 0 --iterations 1 --no-stray --stale-backup firefox.exe=install-base/firefox-152.0.6/firefox.exe
```

### Disk full (S5)

`--install-root <DIR>` puts each attempt's install tree in
`<DIR>\<run>\install` instead of `work\<run>\install`, e.g. on a small
volume; `patch\`, the profiles and every record stay in `work\<run>\`. The
updater needs the real path (it refuses one that canonicalizes differently,
and a junction), so the tree is not linked from `work\`: before the snapshot
rename it is moved (same volume) or copied back (another volume) into the
snapshot, and `<DIR>\<run>\` is deleted (`<snapshot>\install-root.txt`).
`--fill-to <FILE>` then creates a filler beside the install after staging,
sized from the MAR so that space runs out halfway through the updater's
write of FILE's new content; it refuses with the space budget if the point
is out of reach (the updater already writes more than the free space before
FILE). The operator's small volumes are `Z:` (495 MB) and `Y:` (1.5 GB).
Note that a partial writes every decompressed patch to `updating\` before
anything else (344 MB for 156.0b5 -> 157.0b1), so on `Z:` a partial runs out
of space in PREPARE (`failed: 70`) and a complete one at `xul.dll`'s draft:

```powershell
cargo run --release -- --from 156.0b5 --to 157.0b1 --complete-update --delays 0 --iterations 1 --no-stray --install-root Z:\i1
cargo run --release -- --from 156.0b5 --to 157.0b1 --delays 0 --iterations 1 --no-stray --install-root Y:\i1 --fill-to firefox.exe
```

## Session restore

A second extension (branch `session-restore`) asks what a failed update does
to the user's open tabs: can the session fail to be restored for a user who
set "Open previous windows and tabs" (`browser.startup.page = 3`), and can
all the tabs be lost for good? In short:
yes to both, but the measured loss needs a Firefox opened and closed in the
middle of a `152.0.6 -> 153.0` update, a retry loop, or a click on "Start
New Session"; the updater itself never touches the profile. SR1 ("Create
New Profile" at the lockout) and SR8 (reinstall, Refresh) need a VM and are
still to run.

A **seeded** profile holds a real session: the FROM build is launched
visible with N tabs pointing at a loopback marker server (each restored tab
requests its URL, so a restore is observed, not guessed) and closed with
`WM_CLOSE`. The harness reads the session files itself (mozlz4) and gives
each launch a verdict (`RESTORED` / `DEGRADED` / `NOT-RESTORED`, or
`LOCKOUT` / `NO-START` / `CRASHED` / `EXITED` / `NO-EXE`) and the profile an on-disk one
(`IN <file>...`, `HIDDEN` when the tabs survive only in files the load order
does not reach first, `LOST`). Every Firefox it starts has its own profile
under `work\` (`--new-instance --profile`, `MOZ_NO_REMOTE=1`), and holds that
install's update mutex, so it cannot update itself. Visible windows appear on
the desktop; the harness closes them.

- **Seeding:** `--seed-session <N>` (a fresh profile, page 3 unless
  `--startup-page <V>`; `--resume-session-once` as a "Restart to update" quit
  leaves it; `--seed-exit kill` for a crash), or `--seed-from <DIR>` to go on
  with an earlier run's profile (`--marker-port <P>` keeps its URLs served);
  `--seed-pad` makes the session larger.
- **Race-free sequences:** `--session-seq STEP,...`, each step
  `<tree>:<exit>[+<mod>...]` with tree `from`, `to`, `mix` (the `--mix
  FILE,...|binaries` tree: FROM with some files from TO) or an install
  directory, exit `clean` / `kill` / `wait<secs>`, and mods `+headless`,
  `+allow-downgrade`, `+nopage` / `+strip` (a healthy tree plays one that
  does not restore), `+purge` (`MOZ_PURGE_CACHES=1` for that launch),
  `+click=<NAME>` (a button of the downgrade window or
  of `about:sessionrestore`, through UI Automation), `+free=` / `+hold=` /
  `+unfill` (disk full, with `--profile-root <DIR>` / `--fill-profile`).
- **In the sweep:** `--seed-session` seeds each attempt's profile before the
  updater starts; `--stray-exit kill-after-write|close` (with
  `--stray-visible`, `--stray-write-any`) lets the mid-update Firefox write
  its session before it dies or is closed; `--session-relaunch
  tree|to|from|all` relaunches the result and the user's repairs on profile
  copies (`--session-relaunch-purge`: with the startup cache purged); `--relaunch-click <NAME>` clicks in the downgrade window;
  `--drop-window-geometry` avoids a stall seen on this host (SR-O5).
- **Reading:** `--session-report <DIR>` (read-only, no download) reports
  every profile under DIR; `--session-launch` checks the clean / kill
  machinery on a fresh profile.

```powershell
# Baseline: FROM seeds 5 tabs, then TO is launched twice (restored each time?)
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq to:clean,to:clean --tag sr0-demo

# The destroying case: a Firefox opened during a 152.0.6 -> 153.0 update and
# closed normally, the rollback, then a TO and a FROM repair on profile copies
cargo run --release -- --iterations 1 --pause-at new-binaries --hold dependentlibs.list --stray-exit close --stray-visible --relaunch-check --seed-session 5 --session-relaunch to,from --drop-window-geometry --tag sr2-demo

# A launch that does not restore, then the repaired install (SR4 row a)
cargo run --release -- --from 157.0b1 --to 157.0b2 --seed-session 5 --session-seq from:clean,from:clean+nopage+strip,from:clean,from:clean --tag sr4-demo

# What is on disk, per profile
cargo run --release -- --session-report work/sr4-demo-session-1
```

Runs land in `work/[<tag>-]session-<n>/` (sequences: `seed/`, `step<N>/`,
`console-*.txt`, `session-status.txt`) or in the sweep snapshots
(`session-seed.txt`, `session-status.txt`, `stray-session.txt`, ...). A mix
that keeps FROM's `application.ini` runs the profile's cached FROM chrome
unless the step has `+purge`; every session launch
reports whether its startup cache was purged.

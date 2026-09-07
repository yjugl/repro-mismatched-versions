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

## Commands

```powershell
cargo run --release                              # full default sweep, 152.0.6 -> 153.0 (callback on by default)
cargo run --release -- --prepare-only            # just download + extract assets, then stop
cargo run --release -- --iterations 8 --verify   # hit the race harder; auto-launch to confirm the failure
cargo run --release -- --delays 6000,7000,8000,9000 --iterations 8 --verify   # focus the race window
cargo run --release -- --no-callback             # omit updater callback args (not the real flow, but can expose different timing)
cargo run --release -- --from 152.0.6 --to 153.0 # different version pair
cargo run --release -- --nightly --version 155.0a1 --from 20260728095222 --to 20260728214328  # nightly builds by build ID
cargo run --release -- --classify work/<run>-DAMAGED # content-classify an existing tree, no race
cargo run --release -- --interrupt-test             # kill updater mid-update, verify Firefox starts + updates still apply (bug 2060275)
cargo run --release -- --interrupt-test --complete-update  # same but interrupt during a complete-MAR update
cargo run --release -- --nightly --version 155.0a1 --from <id1> --to <id2> --interrupt-test  # both builds must be post-fix (FROM provides updater.exe)
cargo build --release
```

There is **no test suite**. Verification is empirical: a run either produces a
`DAMAGED` tree (success) or does not (the race is timing-dependent — re-run or
raise `--iterations`). `--verify` launches `firefox.exe` from a damaged tree and
reports whether it fails to start.

## Runtime prerequisites (beyond a Rust/MSVC toolchain)

- Must run on Windows — it spawns `firefox.exe`/`updater.exe` and uses Win32 APIs
  (`windows-sys` crate) for process management.
- Network access to `ftp.mozilla.org` (the only host contacted).
- `xz2` builds bundled liblzma, so a C compiler (MSVC) must be present. liblzma is
  required, not optional: Firefox MARs use the x86 BCJ filter that pure-Rust xz
  decoders don't handle.

## Architecture

Five modules; `main.rs` orchestrates the pipeline and the others are the
building blocks.

- **`main.rs`** — CLI parsing (hand-rolled, no clap), `Config`, and the
  `run()` pipeline: prepare assets (download+extract *both* the from and to
  complete MARs, fingerprint both trees) → sweep delays × iterations
  (**serial** — one attempt at a time; the DAMAGED outcome is a filesystem-timing
  race whose window and the hold/settle constants in `updater.rs` are tuned for a
  single attempt running alone, so overlapping attempts contend for CPU/disk,
  slew the updater's backup phase off the window, and suppress the repro. Each
  attempt owns a distinct `work/<run>/` tree. The sweep runs to completion and
  preserves a snapshot of *every* `DAMAGED` tree it reproduces) →
  **successful (non-damaged) attempts are dropped** (their `work/<run>/` is
  deleted), and on a `DAMAGED` outcome the tree is snapshotted to
  `work/<run>-DAMAGED/` — with the updater's `patch/` directory
  (containing `update.mar`, `update.status`, `update.log`) and a
  generated `file-status.txt` (per-file sha256 status: matches-neither first,
  then at-FROM / at-TARGET / identical-in-both / missing) — then optionally
  `--verify`. `TreeState::Damaged` is the reproduction target. `--classify
  <dir>` runs the same content classifier against any existing tree, prints the
  report, writes `file-status.txt` into it, and stops (handy for re-inspecting a
  preserved snapshot without a race). Note: `--classify` still runs the full
  prepare phase (downloads + extraction) to build the reference trees it
  classifies against.
- **`mozilla.rs`** — release and nightly MAR download URLs (release:
  version+platform-keyed; nightly: build-ID+version+platform-keyed, directory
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
- **`updater.rs`** — the core of the repro. `launch_during_update()` stages the
  pending update, starts `updater.exe` non-staged/in-place
  (`updater.exe 3 <patch> <install> <install> first 0`; by default it
  additionally passes `<install> <firefox.exe>` as callback args, matching the
  real update flow — `--no-callback` omits them),
  launches `firefox.exe --headless` mid-update to race the file locks, then
  classifies the resulting tree **by content** (`manifest::classify`, *not*
  `update.status`) into `Updated` / `RollbackOk` / `UpdatedDirty` / `Damaged`.
  `verify_startup()` re-launches Firefox from a damaged tree to observe the
  failure. Firefox teardown is two-phase, both using native Win32 APIs
  (`windows-sys`): first `kill_tree` terminates the Firefox process tree by PID
  (enumerates the process tree via `CreateToolhelp32Snapshot` and terminates each
  descendant), then `kill_firefox_in` runs a belt-and-suspenders cleanup scoped
  to the attempt's own install dir by querying each `firefox.exe` process's full
  image path via `QueryFullProcessImageNameW` — so it only kills browsers
  launched from this attempt's tree (including the callback-launched instance),
  never an unrelated one.

### Three non-obvious design decisions (read these before "fixing" them)

1. **The signed base comes from the complete MAR, not `target.zip`.** The partial
   MAR patches Authenticode `.sig` files that exist only in the *signed* released
   tree. The Taskcluster `target.zip` is the *unsigned* CI artifact and lacks
   those, so the partial can't apply against it. `mar.rs` reconstructs the exact
   signed tree from the complete MAR instead (verified by `xul.dll.sig` presence).
   Do not switch the harness to `target.zip`.

2. **The damage is a real filesystem race, driven by timing.** By default the
   updater is invoked with callback args (matching the real update flow,
   wait-pid `0`). The callback only prevents the *old* Firefox from interfering;
   the *new* Firefox launched mid-update by the harness races freely, and the
   race reproduces reliably in adaptive mode. `--no-callback` omits the callback
   args, which can expose different timing but is not the real update flow.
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

## Runtime layout (all git-ignored)

```
downloads/                     complete (from + to) + partial MARs
install-base/firefox/          pristine signed "from" build (release mode)
install-base/firefox-<to>/     pristine signed "to" reference build (release mode)
install-base/firefox-nightly-<buildid>/  pristine signed nightly build (nightly mode)
install-base/firefox-*.manifest.tsv   size+sha256 fingerprints of each base (cached)
work/<run>/                    per-attempt install/ + patch/ + ffprofile/ (deleted
                               unless the attempt is DAMAGED)
work/<run>-DAMAGED/            snapshot of a reproduced mixed-version tree, plus
                               patch/ (update.mar, update.status, update.log)
                               and file-status.txt
```

Only `DAMAGED` attempts survive: every other `work/<run>/` is removed as soon as
it is classified, so `work/` accumulates only reproductions.

`build_signed_base()` and `download()` both cache: they skip work if the output
already looks complete. Delete `install-base/` or `downloads/` to force a refetch.

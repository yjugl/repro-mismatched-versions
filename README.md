# bug1681745-repro

A minimal, self-contained Rust harness that leaves a Firefox install in a
**mixed-version state** via a partial-update race, on **Windows**
(win64, win32, win64-aarch64 via `--platform`). The
mixed-version install tree can exercise various mismatched-version failures.

It downloads genuine Mozilla release assets, applies a partial MAR the way
Firefox's own `updater.exe` does, and drives the launch-during-update file-lock
race that can leave the install tree with binaries and `omni.ja` from **two
different versions**. By default it goes from **152.0.6 → 153.0**.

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

# Only fetch + extract the assets, then stop
cargo run --release -- --prepare-only

# Hit the race harder, and auto-launch Firefox from the damaged tree to check startup
cargo run --release -- --iterations 5 --verify

# Custom launch-delay sweep (milliseconds)
cargo run --release -- --delays 0,1000,4000,8000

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
   `https://ftp.mozilla.org/pub/firefox/releases/153.0/update/win64/en-US/firefox-152.0.6-153.0.partial.mar`.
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
   `UPDATED` / `ROLLBACK-OK` / `UPDATED-DIRTY` / `DAMAGED`. Non-DAMAGED
   attempts are deleted immediately; only DAMAGED trees are preserved.
5. **On DAMAGED**, the tree is snapshotted under `work/<run>-DAMAGED/`. With
   `--verify`, `firefox.exe` is launched headless from it: a healthy build stays
   running, whereas the mixed-version tree exits early with a non-zero code
   (some mismatched-version failure), which is reported.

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
install-base/firefox/          pristine signed "from" build (extracted complete MAR)
install-base/firefox-<to>/     pristine signed "to" reference build
install-base/firefox-*.manifest.tsv   size+sha256 fingerprints (cached)
work/<run>/                    per-attempt install/ + patch/ + ffprofile/
                               (deleted after classification unless DAMAGED)
work/<run>-DAMAGED/            snapshot: the install tree, plus patch/
                               (update.mar, update.status, update.log)
                               and a generated file-status.txt
```

## Reproducing the failure manually

After a DAMAGED tree is produced:

```powershell
& "work\<run>-DAMAGED\firefox.exe" --new-instance --profile "$env:TEMP\ff-repro-test"
```

Firefox will not start normally from a mixed-version tree.
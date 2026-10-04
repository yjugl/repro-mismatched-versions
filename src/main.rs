//! Leave a Firefox install in a mixed-version state via a partial-update race.
//! Sweeps launch delays x iterations, classifies each resulting tree by content,
//! and snapshots every DAMAGED (mixed-version) tree it produces.

mod crash_report;
mod env;
mod hang;
mod launch_tree;
mod logscan;
mod manifest;
mod mar;
mod mix;
mod mozilla;
mod profile;
mod profile_root;
mod scanner;
mod session;
mod session_launch;
mod session_seq;
mod session_sweep;
mod stray_session;
mod uia;
mod update_lock;
mod updater;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use updater::TreeState;

/// `--chain` step 2's MAR.
#[derive(Clone, PartialEq, Eq)]
enum ChainMode {
    /// The step-1 MAR again (partial, or complete with --complete-update).
    Same,
    /// The TO complete MAR (the complete fallback).
    Complete,
    /// `--chain-mar <to>-<to2>`: the partial to the next version TO2.
    Next(String),
}

impl ChainMode {
    fn label(&self) -> &str {
        match self {
            ChainMode::Same => "same",
            ChainMode::Complete => "complete",
            ChainMode::Next(v) => v,
        }
    }
}

/// `--manifest-variant` (H1): the M-table MAR variants, inserted right
/// after the manifest's `type` line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestVariant {
    /// `remove "firefox.exe.moz-backup"`.
    Mr1,
    /// `remove "<path>.moz-backup"` for every patch/add/remove target of a
    /// partial, firefox.exe first.
    Mra,
    /// `rmdir "firefox.exe.moz-backup/"` (partials only).
    Mg,
    /// MRA's lines for a complete MAR (every added path and every
    /// `remove` target).
    Mc,
    /// MC, plus firefox.exe last (`--apply-first dependentlibs.list
    /// --apply-last xul.dll,browser/omni.ja,omni.ja,firefox.exe`).
    Mcl,
    /// J1 (phase J), partials: C0/C1 (`remove "firefox.exe.moz-backup"`,
    /// `remove "firefox.exe .moz-backup"`) after `type`, and firefox.exe's
    /// genuine line replaced in place by the P/A pair (`MX_PAIR`), whose
    /// entries `firefox.exe` / `firefox.exe ` both hold the TO exe.
    Mx,
    /// MX's lines in a complete MAR, with `type "partial"` (no FROM
    /// precomplete pass).
    Mxc,
    /// MX's lines keeping the MAR's `type`, plus a TO `precomplete` entry
    /// without `remove "firefox.exe"` (complete, or partial: the partial's
    /// `add "precomplete"` entry is replaced the same way).
    Mxck,
}

/// J1: MX's pair, replacing firefox.exe's genuine `patch`/`add` line. P
/// (plain slot) runs when no `firefox.exe.moz-backup` exists at Prepare, A
/// (the trailing-space alias slot, whose backup is `firefox.exe .moz-backup`)
/// when one does.
const MX_PAIR: [&str; 2] = [
    r#"add-if-not "firefox.exe.moz-backup" "firefox.exe""#,
    r#"add-if "firefox.exe.moz-backup" "firefox.exe ""#,
];

/// J1: MX's C0 and C1, inserted right after `type`.
const MX_CLEANUP: [&str; 2] = [r#"remove "firefox.exe.moz-backup""#, r#"remove "firefox.exe .moz-backup""#];

/// Non-manifest parts of a MAR edit (J1): entries appended to / replaced in
/// the MAR by `mar::rewrite_mar_manifest`.
#[derive(Default)]
struct EntryEdits {
    extra: Vec<(String, Vec<u8>)>,
    replace: Vec<(String, Vec<u8>)>,
}

impl EntryEdits {
    fn extra_refs(&self) -> Vec<(&str, &[u8])> {
        self.extra.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect()
    }
    fn replace_refs(&self) -> Vec<(&str, &[u8])> {
        self.replace.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect()
    }
}

/// `precomplete` text without its `remove "firefox.exe"` line (MXCK's TO
/// entry, `--from-precomplete-no-exe`'s FROM file). Line endings kept.
fn precomplete_without_exe(text: &str, what: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut dropped = 0;
    for line in text.split_inclusive('\n') {
        if line.trim() == r#"remove "firefox.exe""# {
            dropped += 1;
            continue;
        }
        out.push_str(line);
    }
    if dropped == 0 {
        return Err(format!("{what}: no `remove \"firefox.exe\"` line in precomplete"));
    }
    Ok(out)
}

/// J1: the in-place part of MX/MXC/MXCK on `manifest` (after any reorder,
/// before `--force-fail-*` and the after-`type` lines): firefox.exe's genuine
/// `patch`/`add` line -> `MX_PAIR`, MXC's `type "partial"`, MXCK's
/// `precomplete`; and the entries this needs (`mar` = the MAR edited,
/// `to_base` = the TO reference tree the exe and precomplete come from).
fn mx_edit(v: ManifestVariant, manifest: &str, mar: &std::path::Path, to_base: &std::path::Path) -> Result<(String, EntryEdits), String> {
    let names = mar::entry_names(mar)?;
    let mut lines: Vec<String> = Vec::new();
    let (mut exe_lines, mut pre_line) = (0, None::<String>);
    for line in manifest.lines() {
        let t = line.trim();
        let op = t.split_whitespace().next().unwrap_or("");
        let target = manifest_target_file(line);
        if target == Some("firefox.exe") && matches!(op, "patch" | "add") {
            exe_lines += 1;
            lines.extend(MX_PAIR.iter().map(|s| s.to_string()));
        } else if v == ManifestVariant::Mxc && t.starts_with("type ") {
            lines.push(r#"type "partial""#.to_string());
        } else if v == ManifestVariant::Mxck && target == Some("precomplete") && matches!(op, "patch" | "add") {
            pre_line = Some(op.to_string());
            lines.push(r#"add "precomplete""#.to_string());
        } else {
            lines.push(line.to_string());
        }
    }
    if exe_lines != 1 {
        return Err(format!(
            "--manifest-variant {}: expected exactly one `patch`/`add` line for firefox.exe in updatev3.manifest, found {exe_lines}",
            v.label()
        ));
    }
    let mut text = lines.join("\n");
    if manifest.ends_with('\n') {
        text.push('\n');
    }
    let exe_path = to_base.join("firefox.exe");
    let exe = std::fs::read(&exe_path).map_err(|e| format!("--manifest-variant {}: read {}: {e}", v.label(), exe_path.display()))?;
    let mut edits = EntryEdits::default();
    // A partial has no `firefox.exe` entry (its `firefox.exe.patch` stays,
    // unused); a complete MAR's own `firefox.exe` entry serves P.
    if !names.iter().any(|n| n == "firefox.exe") {
        edits.extra.push(("firefox.exe".to_string(), exe.clone()));
    }
    edits.extra.push(("firefox.exe ".to_string(), exe));
    if v == ManifestVariant::Mxck {
        if pre_line.is_none() {
            return Err("--manifest-variant MXCK: no `add`/`patch` line for precomplete in updatev3.manifest".to_string());
        }
        let content = mxck_precomplete(to_base)?;
        if names.iter().any(|n| n == "precomplete") {
            edits.replace.push(("precomplete".to_string(), content));
        } else {
            edits.extra.push(("precomplete".to_string(), content));
        }
    }
    Ok((text, edits))
}

/// MXCK's TO `precomplete`: the TO reference's, without `remove "firefox.exe"`.
fn mxck_precomplete(to_base: &std::path::Path) -> Result<Vec<u8>, String> {
    let p = to_base.join("precomplete");
    let text = std::fs::read_to_string(&p).map_err(|e| format!("--manifest-variant MXCK: read {}: {e}", p.display()))?;
    Ok(precomplete_without_exe(&text, "--manifest-variant MXCK (TO)")?.into_bytes())
}

impl ManifestVariant {
    fn parse(s: &str) -> Option<ManifestVariant> {
        Some(match s.to_ascii_uppercase().as_str() {
            "MR1" => ManifestVariant::Mr1,
            "MRA" => ManifestVariant::Mra,
            "MG" => ManifestVariant::Mg,
            "MC" => ManifestVariant::Mc,
            "MCL" => ManifestVariant::Mcl,
            "MX" => ManifestVariant::Mx,
            "MXC" => ManifestVariant::Mxc,
            "MXCK" => ManifestVariant::Mxck,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            ManifestVariant::Mr1 => "MR1",
            ManifestVariant::Mra => "MRA",
            ManifestVariant::Mg => "MG",
            ManifestVariant::Mc => "MC",
            ManifestVariant::Mcl => "MCL",
            ManifestVariant::Mx => "MX",
            ManifestVariant::Mxc => "MXC",
            ManifestVariant::Mxck => "MXCK",
        }
    }

    /// J1: MX, MXC or MXCK (the firefox.exe slot pair).
    fn is_mx(self) -> bool {
        matches!(self, ManifestVariant::Mx | ManifestVariant::Mxc | ManifestVariant::Mxck)
    }

    /// `Some(true)`: complete MARs only; `Some(false)`: partials only; `None`: both.
    fn needs_complete(self) -> Option<bool> {
        match self {
            ManifestVariant::Mra | ManifestVariant::Mg | ManifestVariant::Mx => Some(false),
            ManifestVariant::Mc | ManifestVariant::Mcl | ManifestVariant::Mxc => Some(true),
            ManifestVariant::Mr1 | ManifestVariant::Mxck => None,
        }
    }

    /// The error for applying this variant to a partial (`complete` false) or
    /// complete MAR, if it does not fit.
    fn check_kind(self, complete: bool, what: &str) -> Result<(), String> {
        match self.needs_complete() {
            Some(true) if !complete => Err(format!("{what} {} is for complete MARs (--complete-update)", self.label())),
            Some(false) if complete => Err(format!("{what} {} is for partial MARs (use MC/MCL/MXC with a complete MAR)", self.label())),
            _ => Ok(()),
        }
    }

    /// MCL's reorder (M table): (`--apply-first`, `--apply-last`).
    fn reorder(self) -> Option<(Vec<String>, Vec<String>)> {
        (self == ManifestVariant::Mcl).then(|| {
            (
                vec!["dependentlibs.list".to_string()],
                ["xul.dll", "browser/omni.ja", "omni.ja", "firefox.exe"].iter().map(|s| s.to_string()).collect(),
            )
        })
    }

    /// The lines to insert after `type`, generated from `manifest` (after
    /// any reorder).
    fn lines(self, manifest: &str) -> Vec<String> {
        match self {
            ManifestVariant::Mr1 => vec![r#"remove "firefox.exe.moz-backup""#.to_string()],
            ManifestVariant::Mg => vec![r#"rmdir "firefox.exe.moz-backup/""#.to_string()],
            ManifestVariant::Mx | ManifestVariant::Mxc | ManifestVariant::Mxck => {
                MX_CLEANUP.iter().map(|s| s.to_string()).collect()
            }
            ManifestVariant::Mra | ManifestVariant::Mc | ManifestVariant::Mcl => {
                let mut targets: Vec<String> = Vec::new();
                for line in manifest.lines() {
                    let op = line.split_whitespace().next().unwrap_or("");
                    if !matches!(op, "patch" | "patch-if" | "add" | "add-if" | "add-if-not" | "remove") {
                        continue;
                    }
                    if let Some(t) = manifest_target_file(line) {
                        let t = t.replace('\\', "/");
                        if !targets.contains(&t) {
                            targets.push(t);
                        }
                    }
                }
                if let Some(i) = targets.iter().position(|t| t == "firefox.exe") {
                    let ff = targets.remove(i);
                    targets.insert(0, ff);
                }
                targets.iter().map(|t| format!("remove \"{t}.moz-backup\"")).collect()
            }
        }
    }
}

struct Config {
    from: String,
    to: String,
    platform: String,
    delays_ms: Vec<u64>,
    iterations: u32,
    /// O10: `--tag <prefix>`: prefixed to every `work/<run>` name (and so its snapshot).
    tag: Option<String>,
    verify: bool,
    prepare_only: bool,
    classify: Option<PathBuf>,
    profile_status: Option<PathBuf>,
    relaunch: Option<PathBuf>,
    swap_test: bool,
    relaunch_check: bool,
    /// `--relaunch-visible` (G16, O5): the relaunch without `--headless`.
    relaunch_visible: bool,
    /// `--relaunch-click <NAME>` (SR-F1): the downgrade window's button
    /// clicked through UI Automation instead of `WM_CLOSE`.
    relaunch_click: Option<uia::ClickSpec>,
    split_dirty: bool,
    callback: bool,
    callback_profile: updater::CallbackProfile,
    /// `--callback-remote` (O13): stray and callback allow remoting.
    callback_remote: bool,
    /// `--callback-visible` (SR-O12): a visible callback, closed cleanly.
    callback_visible: bool,
    /// `--callback-exit <EXIT>` (SR-O17): how the visible callback ends.
    callback_exit: Option<session_launch::SessionExit>,
    lock_test: bool,
    interrupt_test: bool,
    complete_update: bool,
    simulate_removefile: bool,
    tc_partial: bool,
    windbgx: bool,
    custom_updater: Option<PathBuf>,
    apply_first: Vec<String>,
    apply_last: Vec<String>,
    force_fail_before: Option<String>,
    force_fail_after: Option<String>,
    /// `--manifest-insert-after-type <LINE>` (H1, repeatable): lines inserted
    /// right after the manifest's `type` line.
    manifest_insert: Vec<String>,
    /// `--manifest-file <PATH>` (H1): replaces `updatev3.manifest`.
    manifest_file: Option<PathBuf>,
    /// `--manifest-variant <MR1|MRA|MG|MC|MCL>` (H1): the M variants,
    /// generated from the MAR's own manifest.
    manifest_variant: Option<ManifestVariant>,
    /// `--custom-updater-inplace` (H1): complete MARs only; the custom build
    /// replaces `install\updater.exe` and runs from there.
    custom_updater_inplace: bool,
    /// `--from-precomplete-no-exe` (J1, X21): the staged FROM install's
    /// `precomplete` without `remove "firefox.exe"` (FROM reference to match).
    from_precomplete_no_exe: bool,
    /// `--expect-signature-failure` (H1, M0 negative control): apply the
    /// re-written MAR with the stock updater; pass = signature error + tree
    /// untouched.
    expect_signature_failure: bool,
    launch_during: Option<String>,
    hold: Option<String>,
    hold_draft: bool,
    no_stray: bool,
    pause_at: Option<updater::PauseAt>,
    stray_exit: Option<updater::StrayExit>,
    /// `--stray-visible` (SR-D2): the `--pause-at` stray without `--headless`.
    stray_visible: bool,
    /// `--stray-write-any` (SR5-run): `kill-after-write` / `close` act on the
    /// stray's first `recovery.jsonlz4` write whatever it holds.
    stray_write_any: bool,
    /// `--startup-crashes <N>` (SR-O15): plant N counted startup crashes and a
    /// crashed previous start before each relaunch / verify / SR-D2 stray launch.
    startup_crashes: Option<i64>,
    /// `--probe-open FILE` (G12): with `--pause-at`, try a shared read open
    /// of FILE at the pause instead of launching a stray.
    probe_open: Option<String>,
    /// `--hold-at-trigger FILE` (G12): with `--pause-at`, open FILE without
    /// `FILE_SHARE_DELETE` at the pause and hold it until the updater exits.
    hold_at_trigger: Option<String>,
    /// `--stray-before` (G12): launch the stray before the updater starts
    /// (no callback lock) and keep it running through the update.
    stray_before: bool,
    /// `--stale-backup FILE[=SRC]` (repeatable): (install-relative FILE, SRC).
    /// `--stale-alias-backup FILE[=SRC]` (J1) adds `"FILE "` (trailing space:
    /// the planted file is `FILE .moz-backup`, MX's alias-slot backup L).
    stale_backups: Vec<(String, Option<PathBuf>)>,
    block_draft: Option<String>,
    /// `--corrupt-source FILE` (repeatable): install-relative `patch` targets.
    corrupt_sources: Vec<String>,
    /// `--kill-at-discard <FILE|first>` (G7): kill the updater in Finish(OK)
    /// just before it deletes `FILE.moz-backup`.
    kill_at_discard: Option<String>,
    /// `--chain <same|complete>` / `--chain-mar <to>-<to2>` (G8): after the
    /// `--kill-at-discard` step, stamp `ffprofile/` with TO and run a second
    /// update with the installed updater.
    chain: Option<ChainMode>,
    /// `--chain-mar <to>-<to2>`: the `<to>` part (must equal `--to`).
    chain_mar_from: Option<String>,
    /// `--chain-next <to>-<to2>` (G9-run): a step 3 after `--chain
    /// same|complete`, the partial TO -> TO2 (the `<to2>` part here).
    /// O28: `same` = step 3 re-applies step 1's MAR (`chain_next_same`).
    chain_next: Option<String>,
    /// `--chain-next`: the `<to>` part (must equal `--to`; none for `same`).
    chain_next_from: Option<String>,
    /// `--chain-next-custom-updater <path>` (O28): step 3 runs this build.
    chain_next_custom_updater: Option<PathBuf>,
    /// `--chain-kill-at-discard <FILE|first>` (O28): step 2 is killed in
    /// `Finish(OK)` as step 1 (needs `--chain-next`).
    chain_kill_at_discard: Option<String>,
    /// `--chain-custom-updater <path>` (H3-run, M9): step 2 runs this build
    /// (copied in as `updater-custom.exe`) instead of the installed updater.
    chain_custom_updater: Option<PathBuf>,
    /// `--chain-manifest-variant <V>` (H3-run, M9): step 2's MAR gets this
    /// `--manifest-variant` edit (needs `--chain-custom-updater`).
    chain_manifest_variant: Option<ManifestVariant>,
    /// `--chain-manifest-variant genuine` (O24): with `--chain same`, step 2
    /// applies the genuine (signed) MAR even when step 1 ran a re-written one.
    chain_genuine: bool,
    /// `--staged` (G10): a staged update (staging into `install\updated\`,
    /// then the replace request), no stray.
    staged: bool,
    nightly: bool,
    /// `--version`: nightly version of both builds (e.g. 155.0a1).
    version: Option<String>,
    /// `--from-version` / `--to-version` (O2): per-side nightly versions,
    /// for a pair across a merge day (157.0a1 -> 158.0a1); each overrides
    /// `--version` on its side.
    from_version: Option<String>,
    to_version: Option<String>,
    /// `--candidates <N>`: TO complete + partial MARs from
    /// `candidates/<to>-candidates/build<N>/` instead of `releases/<to>/`.
    candidates: Option<u32>,
    /// `--scan-logs <PATH>...`: update.logs (or directories of them) to scan
    /// for the stale-backup restore signature, without prepare.
    scan_logs: Vec<PathBuf>,
    /// `--session-report <DIR>` (SR-B1): session files of a profile, or of
    /// every profile under a run/snapshot directory, without prepare.
    session_report: Option<PathBuf>,
    /// Debugging `--mozlz4 decode|encode <IN> <OUT>` / `--mozlz4 check <PATH>...`.
    mozlz4: Option<(String, Vec<PathBuf>)>,
    /// Debugging `--update-lock-check [<INSTALL>...]` (SR-O6).
    update_lock_check: Option<Vec<String>>,
    /// Debugging `--stall-check <PATH>...` (SR-O8).
    stall_check: Vec<PathBuf>,
    /// `--session-launch <EXIT>[,<EXIT>...]` (SR-B2): one session launch of the
    /// FROM tree per exit mode (`clean`, `kill`, `wait<secs>`, `+headless`).
    session_launch: Option<Vec<(session_launch::SessionExit, bool)>>,
    /// `--session-urls <N>` (SR-B2): marker URLs per session launch (default 3).
    session_urls: usize,
    /// `--marker-port <P>` (SR-B2): fixed port for the loopback marker listener.
    marker_port: Option<u16>,
    /// `--seed-session <N>` (SR-B3): seed a profile with N marker URLs.
    seed_session: Option<usize>,
    /// `--seed-from <DIR>` (SR-E1): instead of seeding, copy an earlier run's
    /// seeded profile (and its run's `session-seed.txt`).
    seed_from: Option<PathBuf>,
    /// `--startup-page <V>` (SR-B3): the seed's `browser.startup.page` (default 3).
    startup_page: Option<i64>,
    /// `--resume-session-once` (SR-B3): the seed also sets `resume_session_once`.
    resume_session_once: bool,
    /// `--seed-exit clean|kill` (SR-B3, default clean).
    seed_exit: Option<session_launch::SessionExit>,
    /// `--session-seq STEP,...` (SR-B3): launches on the seeded profile.
    session_seq: Option<Vec<session_seq::SeqStep>>,
    /// `--session-relaunch tree|to|from|all` (SR-D1): session relaunches of a
    /// seeded sweep attempt, before the snapshot rename.
    session_relaunch: Option<Vec<session_sweep::RelaunchKind>>,
    /// `--session-relaunch-purge` (SR-O9): `MOZ_PURGE_CACHES=1` for every
    /// `--session-relaunch` launch.
    session_relaunch_purge: bool,
    /// `--mix FILE,...` (SR-C1): FROM with these files (or `binaries`) from TO.
    mix: Option<Vec<String>>,
    /// `--scanner <ms>` (G15): hold every file created or renamed in
    /// `install/` open (GENERIC_READ, FILE_SHARE_READ) for this long.
    scanner: Option<u64>,
    /// `--scanner-share read|rw|rwd` (G17): the scanner's share mode.
    scanner_share: scanner::Share,
    /// `--scanner-retry <ms>` (G17): retry sharing violations this long.
    scanner_retry: u64,
    /// `--install-root <dir>` (I1): the attempts' install trees go to
    /// `<dir>\<run>\install` (patch/, profiles and records stay in work/).
    install_root: Option<PathBuf>,
    /// `--fill-to <FILE>` (I1): a filler created after staging so that the
    /// install volume runs out of space while the updater writes FILE.
    fill_to: Option<String>,
    /// `--fill-slack <bytes>` (I2b-run): signed bytes added to the free
    /// space `--fill-to` leaves (positive: space runs out later).
    fill_slack: i64,
    /// `--profile-root <dir>` (SR-E2): a `--session-seq` run's profile in
    /// `<dir>\<run>\ffprofile`, brought home at the end.
    profile_root: Option<PathBuf>,
    /// `--fill-profile <BYTES|free=BYTES>` (SR-E2): a filler on the
    /// `--profile-root` volume after the seed.
    fill_profile: Option<profile_root::FillProfile>,
    /// `--seed-pad [top:]<BYTES>` (SR6b-run, `session_seq::set_seed_pad`):
    /// the seed's session files padded; only checked here.
    seed_pad: bool,
    /// `--trim` (O27): drop `install\` and the profiles' contents (but
    /// `compatibility.ini`) from kept snapshots, except each delay's iter1
    /// and every DAMAGED / LOCKOUT one.
    trim: bool,
    /// `--min-free <bytes>` (O27): the sweep stops before an attempt when
    /// `work\`'s volume has less free space (0 = no check).
    min_free: u64,
}

/// O27: default `--min-free` (a kept attempt is ~420 MB, one in progress
/// needs its install tree, drafts and backups on top).
const DEFAULT_MIN_FREE: u64 = 2 * 1024 * 1024 * 1024;

impl Config {
    /// O28: `--chain-next same` (step 3 re-applies step 1's MAR).
    fn chain_next_same(&self) -> bool {
        self.chain_next.as_deref() == Some("same")
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            from: "152.0.6".to_string(),
            to: "153.0".to_string(),
            platform: "win64".to_string(),
            // 0 = adaptive mode: poll update.log and launch Firefox the instant
            // the EXECUTE phase begins (the pristine-tree window).  Static
            // delays are also included to cover different timing scenarios.
            delays_ms: vec![0, 5000, 6000, 7000, 8000, 9000, 10000, 12000],
            iterations: 2,
            verify: false,
            prepare_only: false,
            classify: None,
            profile_status: None,
            relaunch: None,
            swap_test: false,
            relaunch_check: false,
            relaunch_visible: false,
            relaunch_click: None,
            split_dirty: false,
            callback: true,
            callback_profile: updater::CallbackProfile::Separate,
            callback_remote: false,
            callback_visible: false,
            callback_exit: None,
            lock_test: false,
            interrupt_test: false,
            complete_update: false,
            simulate_removefile: false,
            tc_partial: false,
            windbgx: false,
            custom_updater: None,
            apply_first: Vec::new(),
            apply_last: Vec::new(),
            force_fail_before: None,
            force_fail_after: None,
            manifest_insert: Vec::new(),
            manifest_file: None,
            manifest_variant: None,
            custom_updater_inplace: false,
            from_precomplete_no_exe: false,
            expect_signature_failure: false,
            launch_during: None,
            hold: None,
            hold_draft: false,
            no_stray: false,
            tag: None,
            pause_at: None,
            stray_exit: None,
            stray_visible: false,
            stray_write_any: false,
            startup_crashes: None,
            probe_open: None,
            hold_at_trigger: None,
            stray_before: false,
            stale_backups: Vec::new(),
            block_draft: None,
            corrupt_sources: Vec::new(),
            kill_at_discard: None,
            chain: None,
            chain_mar_from: None,
            chain_next: None,
            chain_next_from: None,
            chain_next_custom_updater: None,
            chain_kill_at_discard: None,
            chain_custom_updater: None,
            chain_manifest_variant: None,
            chain_genuine: false,
            staged: false,
            nightly: false,
            version: None,
            from_version: None,
            to_version: None,
            candidates: None,
            scan_logs: Vec::new(),
            session_report: None,
            mozlz4: None,
            update_lock_check: None,
            stall_check: Vec::new(),
            session_launch: None,
            session_urls: 3,
            marker_port: None,
            seed_session: None,
            seed_from: None,
            startup_page: None,
            resume_session_once: false,
            seed_exit: None,
            session_seq: None,
            session_relaunch: None,
            session_relaunch_purge: false,
            mix: None,
            scanner: None,
            scanner_share: scanner::Share::Read,
            scanner_retry: 0,
            install_root: None,
            fill_to: None,
            fill_slack: 0,
            profile_root: None,
            fill_profile: None,
            seed_pad: false,
            trim: false,
            min_free: DEFAULT_MIN_FREE,
        }
    }
}

const USAGE: &str = "\
bug1681745-repro -- leave a Firefox install mixed-version via a partial-update race (built for bug 1681745)

USAGE:
    bug1681745-repro [OPTIONS]

OPTIONS:
    --from <VERSION|ID>   Source version (release, beta or ESR, e.g. 156.0b5,
                          153.3.0esr) or build ID (nightly) [default: 152.0.6]
    --to <VERSION|ID>     Target version (release, beta or ESR, e.g. 157.0b1,
                          153.4.0esr) or build ID (nightly) [default: 153.0]
                          Betas use MAR channel firefox-mozilla-beta, ESRs
                          firefox-mozilla-esr (archive naming: 153.0esr,
                          153.4.0esr); --from and --to must be on one channel.
    --platform <PLAT>     win64 | win32 | win64-aarch64 [default: win64]
    --nightly             Nightly mode: --from and --to are 14-digit build IDs
                          (e.g. 20260728214328). Requires --version, or
                          --from-version and --to-version.
    --version <VER>       Nightly version string of both builds (e.g. 155.0a1).
                          Ignored without --nightly.
    --from-version <VER>  Nightly version of the --from build, overriding
    --to-version <VER>    --version on that side: a pair across a merge day,
                          e.g. --from-version 157.0a1 --to-version 158.0a1
                          (the nightly partial is named after the TO version).
    --candidates <N>      Take the TO complete MAR and the partial from the release
                          candidate candidates/<to>-candidates/build<N>/ instead of
                          releases/<to>/ (FROM still comes from releases/). Cached
                          as firefox-<to>-build<N>.* / install-base/firefox-<to>-build<N>/.
                          Not with --nightly or --tc-partial.
    --delays <MS,MS,...>  Launch delays to sweep, ms  [default: 0,5000,6000,7000,8000,9000,10000,12000]
                          0 = adaptive: poll update.log and launch at the EXECUTE boundary
    --iterations <N>      Iterations per delay         [default: 2]
    --tag <PREFIX>        Prefix every attempt's work/<run> name, and so its snapshot:
                          work/<PREFIX>-<run>-<STATE>... (also work/<PREFIX>-lock-test,
                          -swap, -interrupt*). Letters, digits, '.', '_', '-' only.
    --verify              Launch firefox.exe from a DAMAGED tree; report whether it starts
                          (a startup message box, e.g. the platform-version check,
                          then an exit: NO-START with the box text, SR-O10)
    --prepare-only        Only download & extract assets, then stop
    --no-callback         Omit the updater callback args (install dir + firefox.exe).
                          By default they are passed, matching the real update flow.
    --callback-profile <separate|same>  Profile the updater's callback firefox.exe
                          runs on (forwarded as --headless --new-instance --profile,
                          with MOZ_NO_REMOTE=1). separate = <run>/cbprofile;
                          same = the attempt's <run>/ffprofile  [default: separate]
                          With same, the callback is watched from the updater's
                          start (G16, O3): the harness waits up to 15 s after the
                          updater's exit for it to end (before killing a kept
                          stray), closes and records its message boxes, and
                          reports DOWNGRADE BLOCK / PROFILE LOCKED / NO-START /
                          ... (report
                          and profile-status.txt).
    --callback-remote     With --callback-profile same (O13): let the callback remote
                          its command line into a live stray. The stray runs
                          --headless --profile ffprofile, the callback --profile
                          ffprofile <marker URL> (no --headless: a headless Firefox
                          never acts as a remote client), neither --new-instance,
                          and MOZ_NO_REMOTE / MOZ_NEW_INSTANCE are dropped. The
                          marker URL is served by a loopback listener in the
                          harness, which records who requests it (owning pid of
                          the connection); the callback report adds the stray's
                          remote server window, each request and REMOTED when the
                          stray loaded it. A non-remoted callback is visible (its
                          message boxes are closed by the harness). Sweep only,
                          not with --staged / --chain / --kill-at-discard /
                          --lock-test / --interrupt-test / --windbgx.
    --callback-visible    With --callback-profile same and a seed (--seed-session /
                          --seed-from) (SR-O12): the callback is forwarded
                          --new-instance --profile ffprofile without --headless
                          (MOZ_NO_REMOTE=1 as before), gets the session-test
                          prefs, and is driven as a clean session launch: its
                          browser process (the launcher's child) is closed with
                          WM_CLOSE 2 s after its first recovery.jsonlz4 write
                          (45 s exit wait, CLEAN-THEN-KILLED), its downgrade
                          window / message boxes closed; verdict RESTORED /
                          LOCKOUT / STALLED / ... in the report and
                          session-status.txt, console (from MOZ_LOG=Dump in the
                          updater's environment) in console-callback.txt. Needs
                          no stray alive at the callback: --no-stray, or
                          --pause-at with --stray-exit kill / kill-after-write /
                          close (or a G12 action). Not with --callback-remote /
                          --stray-before / --staged / --chain /
                          --kill-at-discard / --lock-test / --interrupt-test /
                          --swap-test / --windbgx.
    --callback-exit <EXIT>
                          With --callback-visible (SR-O17): how the visible
                          callback ends instead of clean (WM_CLOSE 2 s after its
                          first recovery write): close<secs> (kept open, WM_CLOSE
                          that long after its first sight, then as clean: a user
                          who keeps the restarted Firefox open and closes it),
                          wait<secs> (kept open, killed that long after: a crash
                          / power loss), kill (killed at its first recovery
                          write). The next launch is --session-relaunch's.
    --scan-logs <PATH>... Scan update.logs for the signature of a stale
                          .moz-backup restored by a rollback (G2), then
                          stop (no download/prepare). PATHs are files, or
                          directories searched recursively for *update.log,
                          *update-elevated.log and UpdateLogs\\*.log (the
                          service's secure log, S3 VM collections).
                          Flags a `FINISH <ADD|PATCH|REMOVEFILE> FILE` line with no
                          `EXECUTE ... FILE` before it and no `backup_restore:
                          backup file doesn't exist: FILE.moz-backup` before the
                          next FINISH line (a successful restore logs nothing);
                          staged sessions are skipped. One line per hit
                          (firefox.exe first). A rename_file failure for FILE in
                          that window is a failed restore (NOTRESTD, not a
                          hit); the B1 fix's 'not restoring a backup that this
                          run did not create' line is a refused restore
                          (REFUSED, not a hit). Exit 0 if any hit, 1 if none.
                          The sweep runs the same check on every attempt (report,
                          profile-status.txt, stale-backup.txt).
    --classify <DIR>      Content-classify an existing install tree against the
                          from/to references and print the report, then stop
    --swap-test           Downgrade-lockout positive control, no race (work/swap/):
                          the --to build stamps a fresh profile, the install is
                          replaced by the --from build at the same path, and
                          --from is relaunched on that profile (expect LOCKOUT);
                          controls: --allow-downgrade on a copy and --from on a
                          fresh profile (expect STARTED). Exit 0 if all three hold.
    --relaunch-check      In the sweep, relaunch every AHEAD attempt's tree on its
                          ffprofile before the snapshot rename (LOCKOUT / STARTED /
                          CRASHED / NO-START / EXITED / NO-EXE; NO-START = a
                          startup message box other than the lockout's, e.g. the
                          platform-version check, closed, then an exit before any
                          window, box text in the report; CRASHED = a non-zero
                          exit without such a box, or crashreporter.exe); after a
                          LOCKOUT, also run the
                          --allow-downgrade control on a profile copy. Adds
                          -LOCKOUT to the snapshot name. Exit 0 if at least one
                          LOCKOUT was reproduced (instead of one DAMAGED).
    --relaunch-visible    With --relaunch-check or --relaunch <RUN>: relaunch
                          without --headless (plus --wait-for-browser, so the
                          launcher keeps the process tree), i.e. the real UI.
                          The downgrade window (a Gecko window titled `You've
                          launched an older version of Firefox`, found by
                          EnumWindows on the process tree) is recorded (class,
                          title, UI Automation text) and closed by the harness
                          (= Exit, never `Create New Profile`): LOCKOUT. A
                          normal start opens a visible browser window, killed
                          at the 20 s timeout (STARTED). Do not click anything.
    --relaunch-click <NAME>  (SR-F1, with --relaunch-visible) Click the
                          downgrade window's button NAME through UI Automation
                          (InvokePattern) instead of closing it; the buttons
                          found and the one clicked are in the report. `Quit`
                          / `accept` = its `Exit` button (Windows label).
                          `Create New Profile` (`extra1`) writes the real
                          %APPDATA%\\Mozilla\\Firefox\\profiles.ini: refused
                          unless BUG1681745_VM=1 (the SR1 VM scripts only).
    --startup-crashes <N>  (SR-O15) Before each relaunch (--relaunch-check and
                          its control, --relaunch, --swap-test), --verify /
                          --interrupt-test startup check and SR-D2 stray
                          (--stray-exit kill-after-write|close), plant N
                          counted startup crashes in the launch's profile:
                          prefs.js toolkit.startup.recent_crashes = N and
                          last_success = 1 h ago, parent.lock mtime 60 s ago
                          (the previous start crashed), so the start counts
                          N + 1 and, from N = 3 (> max_resumed_crashes),
                          restarts into automatic Troubleshoot Mode. Every
                          one of those launches follows the restart anyway
                          (the startup-crash prediction is in its report):
                          the prompt is recorded and closed (= quit;
                          headless: invisible, the launch is ended 5 s after
                          the predicted restart): TROUBLESHOOT (relaunch
                          verdict, --verify inconclusive, interrupt test 1
                          INCONCLUSIVE = FAIL, the stray's summary)
    --split-dirty         In the sweep report and tallies, show an UPDATED-DIRTY
                          attempt whose only residue is updater.exe moved to
                          tobedeleted\\ (the in-place updater's own in-use exe,
                          as in real updates) as its own row, apart from other
                          UPDATED-DIRTY attempts. Snapshot names are unchanged.
    --lock-test           Hold dependentlibs.list + key DLLs open directly (no Firefox)
                          to confirm the file-lock mechanism produces DAMAGED
    --interrupt-test      Kill updater.exe mid-update, then verify:
                          (1) Firefox can still start from the interrupted tree
                          (2) a non-staged partial update can be applied to it
                          (3) a non-staged complete update can be applied to it
                          Validates the .moz-draft safety net (bug 2060275).
    --complete-update     Use the complete MAR instead of the partial MAR for the update
    --simulate-removefile Before starting the updater, rename dependentlibs.list to
                          dependentlibs.list.moz-backup (simulating the REMOVEFILE that
                          complete-update manifests run early). If the rename is blocked
                          (e.g. --lock-test holds the file open), simulate an update
                          failure. After a failed update, rename it back (rollback).
    --tc-partial          Use the partial MAR from a hardcoded Taskcluster artifact URL
                          instead of the FTP partial
    --windbgx             Launch updater.exe under WinDbgX.exe for debugging.
                          Timeouts are extended to 1 hour so you can step through.
    --custom-updater <PATH>  Copy the given binary into the install tree as
                          updater-custom.exe and launch it instead of the
                          stock updater.exe. The original updater.exe is kept
                          so the MAR can patch it normally. Useful for applying
                          unsigned MARs with a locally-built updater.
    --apply-first <F,F,...>  Move PATCH/ADD/REMOVE operations for these files
                          to the top of updatev3.manifest (in the order given).
                          Rewrites the staged MAR before launching the updater.
    --apply-last <F,F,...>   Move PATCH/ADD/REMOVE operations for these files
                          to the bottom of updatev3.manifest (in the order given).
    --force-fail-before <FILE>  Insert a PATCH instruction for an invalid patch
                          (WILLFAIL.patch -> WILLFAIL) immediately before the
                          action for FILE in updatev3.manifest, causing the
                          updater to fail at that point. Rewrites the MAR.
    --force-fail-after <FILE>   Same as --force-fail-before, but the invalid
                          patch is inserted immediately after the action for
                          FILE, so that file's action succeeds before the
                          updater fails. FILE is matched ignoring trailing
                          spaces/dots, so with MX firefox.exe means after the
                          pair (before: ahead of the first line).
    --manifest-insert-after-type <LINE>  (H1, repeatable) Insert LINE right
                          after the `type` line of updatev3.manifest, e.g.
                          'remove \"firefox.exe.moz-backup\"'. Rewrites the MAR
                          (signature invalid): needs --custom-updater, or
                          --expect-signature-failure.
    --manifest-file <PATH>  (H1) Replace updatev3.manifest with PATH's text
                          (same requirement). Applied first; --apply-*,
                          --force-fail-* and the insertions then edit it.
    --manifest-variant <V>  (H1) the M variants, inserted after `type`
                          (before any --manifest-insert-after-type lines):
                          MR1  remove \"firefox.exe.moz-backup\"
                          MRA  remove \"<path>.moz-backup\" for every patch/add/
                               remove target, firefox.exe first (partial only)
                          MG   rmdir \"firefox.exe.moz-backup/\" (partial only)
                          MC   MRA's lines for a complete MAR (--complete-update)
                          MCL  MC + --apply-first dependentlibs.list
                               --apply-last xul.dll,browser/omni.ja,omni.ja,
                               firefox.exe (not with --apply-*)
                          MX   (J1, partial) remove \"firefox.exe.moz-backup\" +
                               remove \"firefox.exe .moz-backup\" after `type`,
                               and firefox.exe's patch line replaced in place by
                               add-if-not \"firefox.exe.moz-backup\" \"firefox.exe\"
                               add-if \"firefox.exe.moz-backup\" \"firefox.exe \"
                               (trailing-space alias slot); new entries
                               `firefox.exe` and `firefox.exe ` = the TO exe
                          MXC  MX's lines in a complete MAR, with type \"partial\"
                               (no FROM precomplete pass)
                          MXCK MX's lines keeping `type`, plus a TO precomplete
                               entry without remove \"firefox.exe\" (the TO
                               reference's precomplete follows); complete, or a
                               partial (its add \"precomplete\"). Not with --chain
                          Same requirement. The manifest used is saved as
                          <snapshot>/updatev3.manifest.txt; the MAR goes to
                          work/mars/.
    --custom-updater-inplace  (H1) With --custom-updater and
                          --complete-update: copy the custom build over
                          install\\updater.exe and run it from there (the
                          real in-place invocation; the FROM reference's
                          updater.exe becomes the custom build, so a rollback
                          that restores it is at-FROM).
    --from-precomplete-no-exe  (J1, X21) Drop remove \"firefox.exe\" from the
                          staged FROM install's precomplete (a copy of the base
                          in work/precomplete-base-<from>/, or the
                          --custom-updater-inplace base) and swap its hash in the
                          FROM reference: the install after one MXCK release.
    --expect-signature-failure  (H1, M0 negative control) Apply the rewritten
                          MAR with the stock updater, no stray (implies
                          --delays 0 --no-stray). An attempt passes if
                          update.log has `failed: 19` (CERT_VERIFY_ERROR) and
                          no DRAFT/EXECUTE/FINISH line, and the tree is
                          byte-identical to FROM with no residue
                          (signature-control.txt). Exit 0 iff all pass.
    --launch-during <FILE>  In adaptive mode (delay 0), launch Firefox when the
                          updater starts patching FILE instead of dxcompiler.dll.
                          The trigger is FILE.moz-backup appearing AND FILE
                          itself existing (so for complete-update REMOVE/ADD
                          pairs, it waits for the ADD, not just the REMOVE).
    --hold <FILE>         Hold install-relative FILE (e.g. dependentlibs.list,
                          browser/omni.ja) open without FILE_SHARE_DELETE from
                          before the updater starts until it exits, so the
                          stock signed updater fails renaming it (failed: 7)
                          and rolls back. No MAR rewrite. FILE must be a target
                          in updatev3.manifest. Not with --lock-test.
    --pause-at <new-binaries|FILE|commit:FILE>  Deterministic stray launch:
                          suspend updater.exe when the trigger is reached,
                          launch the stray firefox.exe while it is frozen, wait
                          (up to 20 s) for its profile stamp, then resume it.
                          new-binaries = firefox.exe and xul.dll both have the
                          --to size (confirmed by hash while suspended); FILE =
                          the --launch-during trigger; commit:FILE (post-fix
                          156+ updaters only) = the updater is blocked inside
                          FILE's EXECUTE commit (FILE.moz-draft -> FILE
                          rename) by an oplock on the draft, armed once DRAFT
                          wrote it. Implies --delays 0; attempts are named
                          pause-iter<N>. With new-binaries, a --hold FILE must
                          come after both binaries in updatev3.manifest. Not
                          with --windbgx or --lock-test, nor with --no-stray
                          unless --probe-open / --hold-at-trigger is given
                          or it is commit:FILE --hold-draft (no stray: a pure
                          EXECUTE failure at FILE, any FILE, e.g. xul.dll).
    --stray-exit <kill|keep|kill-after-write|close>
                          With --pause-at: kill the stray before resuming
                          the updater, or leave it running  [default: keep].
                          SR-D2: kill-after-write keeps it (updater still
                          suspended) until it has written ffprofile/
                          sessionstore-backups/recovery.jsonlz4 after its
                          launch (the write holding the seed's URLs, or any
                          write from 20 s; 30 s timeout), then kills it;
                          close (needs --stray-visible) WM_CLOSEs its windows
                          2 s after that write and waits for its exit (hung
                          45 s after a complete final write, then killed:
                          CLEAN-THEN-KILLED, counted as clean, SR-O11). Both
                          record the timings, the write-to-kill delay, the
                          files, latestBuildID and upgrade backups
                          (report, session-status.txt, stray-session.txt;
                          files in session-after-stray/, console in
                          console-stray.txt)
    --stray-visible       With --pause-at (SR-D2): the stray without
                          --headless (--wait-for-browser, still
                          --new-instance --profile ffprofile, MOZ_NO_REMOTE);
                          its window appears on the desktop, the harness
                          closes it
    --stray-write-any     With --stray-exit kill-after-write|close (SR5-run):
                          act on the stray's first recovery.jsonlz4 write
                          after its launch whatever it holds (default: the
                          write holding the seed's URLs, else any write from
                          20 s, which is too late for an unflushed
                          latestBuildID when the carried session no longer
                          holds the seed)
    --hold-draft          With --pause-at commit:FILE: on resume, keep the
                          draft's handle (no FILE_SHARE_DELETE) open until the
                          updater exits, so FILE's commit rename fails
                          (failed: 7) and the updater rolls back after the
                          stray stamped. FILE must come after both binaries
                          (any FILE with --no-stray: no stray, e.g. commit:
                          xul.dll = an EXECUTE failure before firefox.exe;
                          on a re-written MAR, --manifest-variant / --apply-*,
                          only a note: M19, MCL + commit:omni.ja). A stray
                          that cannot start (firefox.exe absent at the pause,
                          moved to its backup by a complete MAR's precomplete
                          REMOVEFILE) is recorded and the update goes on.
                          Partials from 155 on end with firefox.exe, so for a
                          failure after it use --complete-update, e.g.
                          --complete-update --pause-at commit:browser/omni.ja
                          --hold-draft (156.0b5 -> 157.0b1).
    --probe-open <FILE>   With --pause-at: at the pause, instead of launching a
                          stray, try CreateFile(GENERIC_READ, share read|write|
                          delete) on install-relative FILE (e.g.
                          firefox.exe.moz-backup, to see the updater's callback
                          lock), report success or the Win32 error, close it
                          and resume. No stray (implies --no-stray). Both G12
                          actions run the instant the trigger is seen, before
                          the (slower) suspend call.
    --hold-at-trigger <FILE>  With --pause-at: at the pause, instead of
                          launching a stray, open install-relative FILE without
                          FILE_SHARE_DELETE and hold it until the updater exits
                          (e.g. firefox.exe.moz-backup during Finish(OK)). The
                          open result is reported. No stray. With a FILE
                          trigger, the trigger is busy-polled.
    --stray-before        Launch the stray (on <run>/ffprofile) before the
                          updater starts, wait for its stamp, and keep it
                          running until the updater exits: the updater's
                          callback lock on firefox.exe fails (10 attempts) and
                          it goes ahead without it. The attempt is otherwise
                          stray-free (like --no-stray); failure triggers
                          (--hold, --block-draft, --stale-backup, ...) apply.
                          With --pause-at only together with --probe-open /
                          --hold-at-trigger. Implies --delays 0; attempts are
                          named straybefore-iter<N> (pause-iter<N> with
                          --pause-at). Not with --no-stray, --staged,
                          --kill-at-discard, --launch-during or
                          --callback-profile same.
    --stale-backup <FILE[=SRC]>  Before the updater starts, plant a stale
                          install-relative FILE.moz-backup, as an older failed
                          update leaves behind: a copy of SRC (relative to the
                          repo root, or absolute), or by default FILE's --from
                          content with a marker appended. FILE must be a target
                          in updatev3.manifest and the content must differ from
                          both FILE's --from and --to content. Repeatable. The
                          report says per FILE: restored (FILE now has the
                          planted content), discarded or left (FILE.moz-backup
                          still there); also in <snapshot>\\stale-backup.txt.
                          Conflicts with a stray trigger on FILE (adaptive
                          dxcompiler.dll / --launch-during FILE, --pause-at
                          FILE) unless --no-stray. The fate is `replaced` when
                          FILE.moz-backup is there with other content (e.g. this
                          run's own backup).
    --stale-alias-backup <FILE[=SRC]>  (J1) As --stale-backup, but plants
                          \"FILE .moz-backup\" (L: the backup of MX's alias slot
                          \"FILE \"); its fate is judged against FILE. E.g.
                          --stale-alias-backup firefox.exe=install-base/
                          firefox-152.0.6/firefox.exe. Can be combined with
                          --stale-backup FILE (S + L).
    --block-draft <FILE>  Before the updater starts, create FILE.moz-draft and
                          hold it without FILE_SHARE_DELETE until the updater
                          exits, so a post-fix (156+) updater fails in DRAFT
                          (draft_discard cannot remove it). FILE must be a
                          patch/add target. Pre-fix updaters never open
                          .moz-draft files (the report warns if update.log has
                          no DRAFT line). The report shows the failure phase
                          (last DRAFT/EXECUTE line before `### ... failed`).
                          E.g. D7: --from 156.0b5 --to 157.0b1 --delays 0
                          --no-stray --stale-backup
                          firefox.exe=install-base/firefox-152.0.6/firefox.exe
                          --block-draft xul.dll.sig --verify
    --corrupt-source <FILE>  After staging, flip one byte of the installed
                          patch target FILE (offset 4096 for a PE image, the
                          middle otherwise; size unchanged), so the updater's
                          source CRC check fails (CRC_ERROR, failed: 4): in
                          DRAFT for post-fix (156+) updaters, in EXECUTE
                          (before FILE's backup) for pre-fix ones. The
                          classifier reports that exact content as INJECTED,
                          judged at-FROM (so a clean rollback is ROLLBACK).
                          Repeatable. The report (and <snapshot>\\stale-backup.txt)
                          shows the failure phase and what FILE is now. Not
                          with --complete-update (no source check).
    --kill-at-discard <FILE|first>  Kill updater.exe inside its final cleanup
                          (Finish after a successful Execute), just before it
                          deletes FILE.moz-backup: an RH oplock on the backup is
                          armed once it exists, and the updater is terminated
                          when backup_discard breaks it. Works through the
                          callback lock on firefox.exe.moz-backup. first = the
                          first backup-creating action (with --complete-update,
                          the first precomplete REMOVEFILE). Launches no stray;
                          implies --delays 0; attempts are named
                          kill-<FILE>-iter<N>. The report (and
                          <snapshot>\\kill-at-discard.txt) checks that the last
                          update.log FINISH line is FILE's and compares the
                          leftover .moz-backup files with the predicted ones
                          (FILE's and every later action's; add-if/add-if-not
                          decided on the tree at Prepare, incl. planted
                          backups: with MX, firefox.exe is whichever slot runs,
                          \"firefox.exe \" -> \"firefox.exe .moz-backup\"). E.g. K1:
                          --from 156.0b5 --to 157.0b1 --kill-at-discard xul.dll.
                          Not with --pause-at, --hold, --block-draft,
                          --corrupt-source, --launch-during, --lock-test,
                          --interrupt-test, --windbgx or --simulate-removefile.
    --chain <same|complete>  With --kill-at-discard: a two-step chain (S2).
                          After step 1 (the killed update), the tree's firefox.exe
                          runs on <run>\\ffprofile until it has the --to stamp (then
                          killed), and step 2 runs the *installed* updater.exe
                          (now the --to one; same callback args, no stray) with:
                          same = the step-1 MAR again; complete = the --to
                          complete MAR. With --chain, --block-draft and
                          --corrupt-source apply to step 2 (FILE's installed
                          content is flipped). Tree, profile and --relaunch-check
                          verdicts after each step; attempts are named
                          chain-<step2>-kill-<FILE>-iter<N> and the snapshot state
                          is step 2's. Step 1's update.log, update.status,
                          profile-status.txt and kill-at-discard.txt are kept in
                          <snapshot>\\step1\\, step 2's in <snapshot>\\step2\\ (the
                          top-level patch\\ is step 2's), both reports in
                          <snapshot>\\chain.txt. Exit 0 iff every chain ran end to
                          end. E.g. --from 156.0b5 --to 157.0b1 --kill-at-discard
                          xul.dll --chain same --iterations 1 --relaunch-check.
    --chain-mar <TO>-<TO2>  As --chain, with step 2 = the partial TO -> TO2 (e.g.
                          157.0b1-157.0b2; releases/ only), judged against a third
                          reference tree (install-base\\firefox-<TO2>\\): step 2's
                          tree against (TO, TO2), files matching neither but at
                          FROM are listed apart. Not with --nightly.
    --chain-next <TO>-<TO2>  With --chain same|complete: a step 3 after step 2,
                          the partial TO -> TO2 with the installed updater.exe
                          (non-staged, no stray, no relaunch in between), judged
                          as --chain-mar's step 2. --block-draft /
                          --corrupt-source then apply to step 3. Step 2's records
                          go to <snapshot>\\step2\\ (with stage\\ if staged), step
                          3's to <snapshot>\\step3\\; the snapshot state is step
                          3's. E.g. S2 (d): --kill-at-discard xul.dll --chain
                          complete --staged --chain-next 157.0b1-157.0b2
                          --block-draft xul.dll.sig. Not with --chain-mar.
                          --chain-next same (O28): step 3 re-applies step 1's
                          MAR (a re-written one needs
                          --chain-next-custom-updater), judged against (FROM,
                          TO).
    --chain-next-custom-updater <PATH>  Step 3 runs PATH (as
                          install\\updater-custom.exe) instead of the installed
                          updater.exe.
    --chain-kill-at-discard <FILE|first>  With --chain-next (not --staged):
                          step 2 is killed in Finish(OK) as --kill-at-discard
                          kills step 1 (predicted on the TO tree plus step 1's
                          predicted leftovers; <snapshot>\\step2\\
                          kill-at-discard.txt). E.g. O28: step 1 = MX + S killed
                          at xul.dll (leaves L), --chain complete
                          --chain-kill-at-discard firefox.exe (S next to L),
                          --chain-next same --chain-next-custom-updater
                          UPDATER_BINARIES_NO_VERIF/157.0/updater.exe.
    --chain-custom-updater <PATH>  With --chain / --chain-mar (not --chain-next,
                          not --staged): step 2 runs PATH (copied in as
                          install\\updater-custom.exe, e.g. an unsigned-MAR
                          build) instead of the installed updater.exe.
    --chain-manifest-variant <V>  With --chain-custom-updater: step 2's MAR
                          (the genuine one) gets --manifest-variant V's edit
                          (MR1/MRA/MG/MX for a partial, MC/MCL/MXC for a
                          complete; MX/MXC with --chain same|complete only).
                          Step 1 may itself run --custom-updater with
                          --manifest-variant (J1); then --chain same without
                          --chain-manifest-variant re-applies step 1's MAR and
                          needs --chain-custom-updater;
                          saved as <snapshot>\\step2\\updatev3.manifest.txt.
                          E.g. M9: --kill-at-discard xul.dll --chain same
                          --chain-custom-updater
                          UPDATER_BINARIES_NO_VERIF/157.0/updater.exe
                          --chain-manifest-variant MR1.
                          V = genuine (O24, --chain same only): step 2 applies
                          the genuine signed MAR although step 1 ran a
                          --manifest-variant one (no --chain-custom-updater
                          needed), e.g. an old partial after an MX one.
    --staged              A staged update, as Firefox runs it (no stray): the
                          staging call `updater.exe 3 <patch> <install>
                          <install>\\updated first -1` (no callback; copies the
                          install to updated\\ and applies the MAR there, status
                          applied), then, if applied, the replace request `...
                          first 0/replace <install> <install>\\firefox.exe
                          <callback args>` (install -> install.bak, updated ->
                          install). Reports the staged tree (updated\\ vs --to,
                          with its .moz-backup/.moz-draft files) and classifies
                          the install after the swap. Staging's update.log and
                          update.status are kept in <snapshot>\\stage\\ (patch\\ is
                          the replace's), the report in <snapshot>\\staged.txt.
                          --stale-backup and --corrupt-source act on the staging
                          step (staged sessions have no DRAFT phase and create
                          no backups, so not --block-draft). Implies --delays 0;
                          attempts are named staged-iter<N>. With --chain, step 2
                          is staged instead (step 1 is the killed non-staged
                          update; --block-draft only with --chain-next). Not
                          with --pause-at, --hold, --launch-during,
                          --lock-test, --interrupt-test, --windbgx or
                          --simulate-removefile.
    --scanner <MS>        A security-software-like scanner (S6): a harness
                          thread watches install\\ recursively
                          (ReadDirectoryChangesW) from just before the updater
                          starts until it exits, opens every created or renamed
                          file with GENERIC_READ and FILE_SHARE_READ only and
                          holds it MS milliseconds (several at once). Opens
                          follow the notification (asynchronous, unlike a
                          minifilter). The report counts the opens (held /
                          failed, by Win32 error) and lists the update.log
                          failure lines naming a file the scanner held during
                          that line's second; everything in
                          <snapshot>\\scanner.txt. Works with the stray modes,
                          --no-stray, --pause-at, --kill-at-discard and the
                          failure triggers. Not with --staged, --chain,
                          --lock-test, --interrupt-test or --windbgx.
    --scanner-share <M>   The --scanner share mode (G17): read (default,
                          FILE_SHARE_READ), rw (+ FILE_SHARE_WRITE: the updater
                          can still write a held file but not rename or delete
                          it) or rwd (+ FILE_SHARE_DELETE: a non-conflicting
                          control).
    --scanner-retry <MS>  Retry a --scanner open that fails with a sharing
                          violation (err 32: the writer still has the file
                          open) about every millisecond for up to MS, so the
                          file is scanned as soon as the writer closes it (an
                          on-close scanner). Default 0 (no retry).
    --install-root <DIR>  (I1, S5) Put each attempt's install tree in
                          <DIR>\\<run>\\install instead of work\\<run>\\install
                          (e.g. a small volume, to run out of space); patch\\,
                          the profiles and every record stay in work\\<run>\\.
                          Before the snapshot rename the tree is moved (same
                          volume) or copied back (another volume) into the
                          snapshot and <DIR>\\<run>\\ is removed (<DIR> too, at
                          the end, if this run created it and it is empty).
                          The report and <snapshot>\\install-root.txt say which.
                          DIR is created if missing and made absolute; not
                          inside work\\. Sweep attempts only (every mode, incl.
                          --staged and --chain); not with --lock-test,
                          --interrupt-test, --swap-test, --classify,
                          --profile-status or --relaunch.
    --fill-to <FILE>      (I1) With --install-root: after staging (and any
                          planted file), create <DIR>\\<run>\\fill-to.filler
                          (SetEndOfFile: allocated, like `fsutil file
                          createnew`) sized so that the install volume runs
                          out of space halfway through the updater's write of
                          FILE's new content (its .moz-draft for 156+
                          updaters, the in-place write or `add` for older
                          ones). Budget: the callback copy
                          (firefox.exe.moz-callback), every
                          updating\\<N>.patch (PREPARE, partials), then the
                          --to size of each patch/add action before FILE,
                          each rounded up to the cluster size. Refuses (no
                          run) if the free space after staging is already
                          below the bytes written before FILE, printing the
                          budget (checked before the sweep with an estimate,
                          and again after staging). The budget and the filler
                          are in the report and <snapshot>\\fill-to.txt; the
                          filler is deleted before the copy back. FILE must be
                          a patch/add target. Not with --staged or --chain.
    --fill-slack <BYTES>  (I2b-run) With --fill-to: add BYTES (signed; K/M
                          suffixes, e.g. -512K, 2M) to the free space the
                          filler leaves, i.e. move the out-of-space point
                          later (positive) or earlier (negative). For small
                          targets, where half of FILE is below the metadata
                          and rounding error of the budget.
    --profile-root <DIR>  (SR-E2, with --session-seq) Put the run's profile in
                          <DIR>\\<run>\\ffprofile instead of work\\<run>\\ffprofile
                          (e.g. on Y:), the seed
                          launch included; the console files, step<N>\\ copies
                          and records stay in work\\<run>\\. At the end (also
                          after an error) the profile is moved (same volume)
                          or copied back into work\\<run>\\ and <DIR>\\<run>\\
                          removed (<DIR> too if this run created it and it is
                          empty); profile-root.txt: the volume, the filler,
                          the free space before the seed, after it and
                          around each launch, and how the profile came home.
                          DIR is created if missing, made absolute; not
                          inside work\\.
    --fill-profile <BYTES|free=BYTES>  (SR-E2, with --profile-root) After the
                          seed, create <DIR>\\<run>\\fill-profile.filler: BYTES
                          long, or (free=BYTES) sized so that BYTES stay free
                          on the volume (K/M/G suffixes). Each step then logs
                          the free space around its launch and the console
                          lines that look like failed writes (IOUtils /
                          SessionWriter exceptions,
                          NS_ERROR_FILE_NO_DEVICE_SPACE, ...) in
                          session-status.txt, their count in the summary's
                          end column. Deleted before the copy back.
                          SR6b-run, per step (with --profile-root): the step
                          mods +free=<BYTES> (filler resized or created just
                          before the spawn so that BYTES are free), +hold=<BYTES>
                          (the same, then a thread keeps the free space at
                          BYTES while the launch runs: filler grown when
                          Firefox frees space, shrunk when it writes, so a
                          single write call larger than BYTES fails; a file
                          written in smaller calls, e.g. prefs.js, may get
                          through call by call) and +unfill (filler
                          deleted: the space back); each step also logs
                          whether prefs.js was rewritten and leftover temp
                          files (*.tmp, prefs*.js).
    --seed-pad [global:|top:]<BYTES>  (SR6b-run, --session-seq) After the seed,
                          add BYTES of incompressible text to its session
                          files (sessionstore.jsonlz4, recovery.jsonlz4,
                          recovery.baklz4) under the key bug1681745-repro-pad:
                          in `global` (default; carried into every later
                          write: a large session) or at the top level (top:,
                          dropped by the next write: only the file the next
                          launch copies to its upgrade backup is large).
    --trim                (O27) After each attempt's records are written,
                          delete the snapshot's install\\ (and install.bak\\)
                          and everything in its *profile\\ directories but
                          compatibility.ini, except for each delay's iter1
                          and every DAMAGED or LOCKOUT snapshot. patch\\, the
                          .txt records and step*/stage\\ are always kept.
                          With --seed-session (SR-D1) the ffprofile-*\\ copies
                          are trimmed too, and every profile keeps its session
                          files, prefs.js, Invalidprefs.js and
                          sessionCheckpoints.json.
    --min-free <BYTES>    (O27) Before each sweep attempt, stop the sweep
                          if the volume holding work\\ has less free space
                          (K/M/G suffixes; default 2G; 0 disables the check):
                          the attempts so far are tallied and reported as
                          usual (same exit code rules), plus a stop message.
    --cleanup         Remove Firefox startup registrations (Run keys +
                          scheduled tasks) left by this harness, move the
                          harness's crash reports out of %APPDATA%\\Mozilla\\
                          Firefox\\Crash Reports\\pending\\ into
                          work\\crash-reports\\ (SR-O22), then exit.
    -h, --help            Print this help

DIAGNOSTIC OPTIONS (advanced; not needed for the normal sweep):
    --no-stray            Sweep without launching the stray firefox.exe
                          (updater + --hold only): an injected, race-free
                          failure. With --pause-at only together with
                          --probe-open / --hold-at-trigger.
    --glean-upload        (SR-O21) Let harness-launched Firefox upload its Glean
                          pings to Mozilla's servers (real behaviour; needed to
                          see SR-O20's 30 s shutdown stall). By default every
                          harness profile's user.js has
                          telemetry.fog.test.localhost_port = -1 (FOG fakes
                          each upload, no request); with this flag it is 0.
                          Crash pings are --crash-upload's (SR-O22).
    --crash-upload        (SR-O22 / SR-O23) Let crashes of harness-launched
                          Firefox reach Mozilla (real behaviour). By default
                          every child process gets MOZ_AUTOMATION=1 (a 148+
                          crashreporter.exe's Glean then fakes its crash /
                          cleanup ping uploads, no request),
                          MOZ_CRASHREPORTER_URL = a dead loopback URL (no
                          report submission), USERPROFILE / APPDATA /
                          LOCALAPPDATA in work\\crash-home\\ (Firefox's user
                          data directory, so every crashreporter.exe works on
                          the harness's own Crash Reports\\ and Glean store,
                          never on yours; refused if your AppData folder is
                          redirected) and CURL_HOME = work\\crash-home\\ (a
                          .curlrc with a dead proxy: ESR 140's client uploads
                          with curl); 141-147 trees are refused (their client
                          uploads through Necko first); a teardown that finds
                          a crash client moves the harness's crash reports
                          into work\\crash-reports\\ (index.txt). This flag
                          does none of it.
    --profile-status <RUN>  Print the profile verdict (stamp, exe/xul source,
                          AHEAD / NOT-AHEAD / NO-STAMP) of <RUN>/ffprofile
                          against <RUN>/install, then stop. Read-only.
    --session-report <DIR>  Print the session-store report of a profile, or of
                          every profile under a run/snapshot directory (each
                          subdirectory holding prefs.js or sessionstore*), then
                          stop (no download/prepare, read-only): per session
                          file (clean, recovery, recoveryBackup, cleanBackup,
                          upgrade.jsonlz4-*) its windows, tab URLs, closed
                          counts, session fields and lastSessionState; the
                          prefs.js / user.js session prefs, Invalidprefs.js,
                          sessionCheckpoints.json; the load pick (first file of
                          the load order that parses with a compatible
                          version), orphan upgrade backups, and the seed
                          verdict IN <key>... / HIDDEN / LOST / NO-SEED
                          (<key>(last): only in its lastSessionState;
                          <key>(closed): only in its recently closed tabs or
                          windows; <key>(interstitial): only in the session
                          an about:sessionrestore tab carries, SR7-run).
                          Seeded URLs are recognized by path
                          (/bug1681745-repro/session/, any host and port); the
                          expected set is DIR's (or its parent's)
                          session-seed.txt, else the largest set in any file.
    --session-launch <EXIT>[,<EXIT>...]  (SR-B2) Copy the --from build to
                          work/[<tag>-]session-launch/install and launch it once
                          per EXIT on a fresh profile (profile-<i>-<exit>/) with
                          --session-urls marker URLs (default 3; one tab each,
                          http://127.0.0.1:<port>/bug1681745-repro/session/
                          <dir>/<i>, titled `seed <i>`). Visible
                          (--wait-for-browser; the windows appear on the
                          desktop and the harness closes them) unless
                          +headless. EXIT: clean (WM_CLOSE to the browser
                          window 2 s after the first recovery.jsonlz4 write,
                          45 s for the exit), kill (kill the tree once
                          recovery.jsonlz4 holds the URLs), wait<secs> (kill
                          after that long), close<secs> (SR-O17: WM_CLOSE that
                          long after the start, then as clean). Test-speed prefs are appended to
                          user.js (2 s save interval, also when idle; no close
                          prompts; first-run pages off; console on stdout, to
                          console-<i>-<exit>.txt). Prints the marker hits, the
                          timings, the checks (hits, clean: exit 0 +
                          sessionstore.jsonlz4 with the URLs + clean
                          checkpoints; kill: recovery.jsonlz4 with the URLs,
                          no sessionstore.jsonlz4, crash checkpoints; no
                          process left) and each profile's --session-report;
                          writes session-launch.txt. Exit 0 if every check holds.
    --session-urls <N>    (SR-B2) Marker URLs per --session-launch launch
                          [default: 3].
    --seed-session <N>   (SR-B3, with --session-seq) Seed a fresh profile
                          (work/[<tag>-]session-<n>/ffprofile, n = first free)
                          with N session-marker URLs: prefs.js written before
                          the first launch (browser.startup.page, FROM's
                          browser.startup.homepage_override.mstone / .buildID
                          so later launches take no new-profile branch), then
                          the --from build, copied to <dir>/install, launched
                          visible with the URLs and exited clean (or
                          --seed-exit kill). Writes session-seed.txt (URLs,
                          marker port, FROM version and build IDs, exit mode,
                          the session report after the seed) and seed/.
                          (SR-D1) Without --session-seq: a seeded sweep. In
                          every non-staged sweep path (stray modes,
                          --pause-at, --no-stray, --kill-at-discard, --chain;
                          not --staged alone), each attempt's staged install\\
                          (FROM) seeds its ffprofile\\ the same way, visible,
                          before any trigger is planted or held and before
                          the updater starts (install\\ is listed before and
                          after, and classified: it must still be at FROM).
                          The stray, the callback (--callback-profile same)
                          and --relaunch-check then run on the seeded
                          profile; its FROM stamp turns NO-STAMP into
                          NOT-AHEAD. Every snapshot gets session-seed.txt,
                          session-seed\\, session-after-updater\\ (the files
                          right after the updater) and session-status.txt:
                          the seed, the seed marker requests during the
                          update, the session report and SR6 prefs.js checks
                          (size, the four session prefs, Invalidprefs.js,
                          flags PAGE-CHANGED / PREFS.JS-SHRANK) after the
                          seed, after the updater (after a --chain, after
                          the --relaunch-check relaunch) and after each
                          --session-relaunch, and a summary table.
    --seed-from <DIR>     (SR-E1, instead of --seed-session; in a seeded sweep
                          or with --session-seq) No seed launch: ffprofile\\
                          is a copy of DIR, an earlier seeded run's profile
                          (e.g. <snapshot>\\ffprofile-session-tree,
                          work\\session-<n>\\ffprofile; parent.lock skipped,
                          pkcs11.txt's absolute NSS configdir re-pointed),
                          and the seed (URLs, marker port, FROM, seeded
                          prefs) is read from DIR's parent's (else DIR's)
                          session-seed.txt, copied next to the profile;
                          seed-from.txt records the copy (stamp against this
                          run's FROM, the copied profile's session report,
                          the original record). The marker listener takes
                          the seed's port when --marker-port is not given
                          (warning if it is taken or --marker-port differs:
                          launch verdicts then read NOT-RESTORED, the on-disk
                          seed verdicts still work). Not with --seed-session,
                          --startup-page, --resume-session-once, --seed-exit.
    --startup-page <V>    Seed browser.startup.page (default 3; 1 = default user).
    --resume-session-once Seed also sets browser.sessionstore.resume_session_once,
                          written into prefs.js after the seed's exit (as a
                          Restart-to-update quit leaves it).
    --drop-window-geometry  (SR2-run) Before every session launch (seed,
                          --session-seq step, --session-relaunch), remove the
                          main-window entry from the profile's xulstore.json
                          (SR-O5: a persisted window geometry can make a
                          visible launch stall before SessionStore starts).
                          Off by default (SR-O8: it guards against the stall
                          cascade but is not the trigger; a stall is reported
                          STALLED either way).
    --seed-exit clean|kill  How the seed launch ends (default clean; kill =
                          once recovery.jsonlz4 holds the URLs, a crash).
    --session-relaunch tree|to|from|all  (SR-D1, needs a seeded sweep; comma
                          list) After the --relaunch-check relaunch and before
                          the snapshot rename, per kind: ffprofile\\ copied to
                          ffprofile-session-<kind>\\, then launched visible
                          with no URL and exited clean (the windows appear on
                          the desktop and the harness closes them): tree =
                          the attempt's install\\; to / from = a copy of the
                          TO / FROM reference tree in <run>\\repair-<kind>\\
                          (the user's repair, deleted afterwards; another
                          install path, so the startup cache is invalidated:
                          LastPlatformDir recorded), from with
                          --allow-downgrade when the copy is AHEAD of FROM.
                          Verdicts as --session-seq (RESTORED / DEGRADED /
                          NOT-RESTORED / STALLED / SLOW / LOCKOUT / NO-START / CRASHED /
                          EXITED / NO-EXE), in the report and session-status.txt.
    --session-relaunch-purge  (SR-O9, with --session-relaunch) Each session
                          relaunch runs with MOZ_PURGE_CACHES=1 (the startup
                          cache rebuilt from the tree). Off by default: a real
                          user keeps the profile's cache across an update in
                          place that keeps the version stamp (it is not keyed
                          on omni.ja), so the unpurged relaunch is the
                          realistic one. Every session launch reports its
                          startup cache: purged by the harness (this flag /
                          +purge, or MOZ_PURGE_CACHES inherited from the
                          harness's own environment), invalidated by Firefox
                          itself (compatibility.ini rewritten), or kept.
    --session-seq STEP,...  (SR-B3, needs --seed-session or --seed-from) Race-free,
                          updater-free launches on the seeded profile, in
                          order. STEP =
                          <tree>:<exit>[+<mod>...]; tree = from, to, mix (the
                          --mix tree), or a path to an install directory
                          (copied to <dir>/install in turn, an update in
                          place); exit = clean, kill, wait<secs>, close<secs>
                          (SR-O17: kept open, WM_CLOSE that long after the
                          start, then as clean) (a clean exit
                          killed 45 s after WM_CLOSE but after a complete final
                          write is CLEAN-THEN-KILLED, accepted as clean); mods:
                          +headless (kill / wait only), +allow-downgrade,
                          +nopage (SR-C1: browser.startup.page = 1 written into
                          prefs.js for the launch, the value found put back
                          after it; copies in step<N>/nopage/), +strip (SR-C1:
                          after the exit, every session file the launch wrote,
                          except previous.jsonlz4 / upgrade.jsonlz4-*, loses
                          lastSessionState and its seeded closed tabs, closed
                          windows and group tabs, mtime kept), +click=<NAME>
                          (SR-F1: a button clicked through UI Automation, in
                          the downgrade window instead of closing it, e.g.
                          +click=Quit, or in an about:sessionrestore window,
                          +click=Restore Session / +click=Start New Session;
                          quote the argument; `Create New Profile` refused
                          unless BUG1681745_VM=1; a click that does not happen
                          fails the exit code; SR-O7: +click=Open continues
                          past the Troubleshoot Mode prompt; SR-O16: a second
                          +click=<NAME> only with +click=Open, clicked in the
                          Troubleshoot Mode browser's about:sessionrestore),
                          +safe (SR-O16: -safe-mode on the command line, as
                          Shift held: requested Troubleshoot Mode, its prompt
                          closed = quit unless +click=Open), +free=<BYTES> / +hold=<BYTES> /
                          +unfill (SR6b-run, with --profile-root: see
                          --fill-profile; one per step), +purge (SR-O9:
                          MOZ_PURGE_CACHES=1 for this launch only; the
                          summary's cache column: purge / purge(env) =
                          inherited from the harness's environment /
                          ff-purged / kept), +pref=<NAME>=<VALUE> (SR-O14,
                          repeatable: user_pref(NAME, VALUE) written into
                          prefs.js before the launch and kept, VALUE = true,
                          false, an integer or a quoted string without + , :;
                          refused if user.js sets NAME; the report says what
                          the launch left of it). No URL on the
                          command line: per
                          step the marker hits of the seed, the verdict
                          (RESTORED / DEGRADED / NOT-RESTORED, or STALLED /
                          SLOW / LOCKOUT / NO-START / CRASHED / EXITED / NO-EXE;
                          NO-START as --relaunch-check; STALLED (SR-O8) = a
                          browser window closed or killed by the harness
                          before SessionStore's initSession: its delayed
                          startup never finished, nothing was restored or
                          refused, never counted as NOT-RESTORED; SLOW
                          (SR-O13) = not every seeded hit while
                          SessionStore's restore of its tabs had not
                          finished 5 s before the harness ended the launch,
                          or had finished on a starved host (CPU >= 90 %),
                          never counted as NOT-RESTORED / DEGRADED; every launch
                          report has a `delayed startup:`, a `restore
                          (SR-O13):` and a `host CPU` line), the stamp, the session
                          report, and a copy of the session files, prefs.js,
                          sessionCheckpoints.json and compatibility.ini in
                          <dir>/step<N>/. All in session-status.txt (with a
                          summary table). Exit 0 if the seed worked, every
                          step ran and every +nopage / +strip did its job.
    --mix FILE,...        (SR-C1, with --prepare-only or a --session-seq `mix`
                          step) Build work/mix-<from>-<to>-<hash8>/install: the
                          FROM tree with FILE,... taken from TO (deleted if TO
                          has none); `binaries` = every file that differs
                          except omni.ja and browser/omni.ja. Reused if it
                          still classifies as the mix; file-status.txt (the
                          content classifier) and mix.txt beside it.
    --marker-port <P>     Bind the loopback marker listener (O13 / session
                          markers) on port P instead of an ephemeral port
                          (error if taken), so a later invocation can serve
                          URLs seeded by an earlier one.
    --relaunch <RUN>      Relaunch <RUN>/install on a copy of <RUN>/ffprofile
                          (in work/relaunch-probe/, so the run's stamp is kept)
                          and print the verdict (as --relaunch-check), then
                          stop. A lockout shows a real message box, which the
                          harness closes itself.

DEBUGGING OPTIONS (no download/prepare; each runs, prints and stops):
    --mozlz4 decode|encode <IN> <OUT>  (SR-B1) Decode a mozlz4 session file
                          (sessionstore.jsonlz4, *.baklz4, upgrade.jsonlz4-*)
                          to JSON, or encode JSON to mozlz4.
    --mozlz4 check <PATH>...  Decode, parse, re-encode and decode again every
                          *.jsonlz4 / *.baklz4 / upgrade.jsonlz4-* file under
                          PATH (files or directories) and compare; one line
                          per file, exit 0 iff all pass.
    --update-lock-check [<INSTALL>...]  (SR-O6) Check the install-path hash
                          behind Firefox's per-install update mutex (which the
                          harness holds around every Firefox it launches): the
                          computed CityHash64 of every path in the registry's
                          TaskBarIDs against its value, then each INSTALL's
                          update root. Exit 0 iff all match.
    --stall-check <PATH>...  (SR-O8) The STALLED rule on every console-*.txt
                          under PATH (files, or directories two levels
                          down): SessionStore log lines but no initSession
                          before the first shutdown line (onClose /
                          onQuitApplicationGranted). The launch's window
                          gate and verdict precedence are not applied.
                          SR-O13: a restore column (- = no restore
                          attempted, ok, threw; creating / no-wr /
                          short:<ms> = SLOW's unfinished-restore rule with
                          the first shutdown line for the harness's action;
                          SLOW also needs no marker hit, not read here).
";

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS, // --help
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    // SR-O22 / SR-O23: before any thread or child process, so every
    // Firefox, updater and crashreporter.exe inherits it.
    // Not for the read-only modes run() handles first (no Firefox launch;
    // --session-report also runs in the SR1 VM).
    let read_only = !cfg.scan_logs.is_empty()
        || cfg.session_report.is_some()
        || cfg.mozlz4.is_some()
        || cfg.update_lock_check.is_some()
        || !cfg.stall_check.is_empty();
    if let Err(e) = if read_only { Ok(()) } else { crash_report::apply_env() } {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    match run(&cfg) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The seed of `--seed-session` (SR-B3 / SR-D1) or `--seed-from` (SR-E1).
fn seed_source(cfg: &Config) -> Option<session_seq::SeedSource> {
    if let Some(src) = &cfg.seed_from {
        return Some(session_seq::SeedSource::From(src.clone()));
    }
    cfg.seed_session.map(|n| {
        session_seq::SeedSource::Fresh(session_seq::SeedSpec {
            n,
            startup_page: cfg.startup_page.unwrap_or(3),
            resume_session_once: cfg.resume_session_once,
            exit: cfg.seed_exit.unwrap_or(session_launch::SessionExit::Clean),
        })
    })
}

fn run(cfg: &Config) -> Result<ExitCode, String> {
    if !cfg.scan_logs.is_empty() {
        return scan_logs(&cfg.scan_logs);
    }
    if let Some(dir) = &cfg.session_report {
        return session::report_cmd(dir);
    }
    if let Some((mode, paths)) = &cfg.mozlz4 {
        return session::mozlz4_cmd(mode, paths);
    }
    if let Some(paths) = &cfg.update_lock_check {
        return Ok(ExitCode::from(update_lock::self_check(paths) as u8));
    }
    if !cfg.stall_check.is_empty() {
        return session_launch::stall_check_cmd(&cfg.stall_check);
    }
    // --marker-port (SR-B2): bind now, so a taken port fails before any work.
    if let Some(port) = cfg.marker_port {
        updater::set_marker_port(port);
        updater::marker_port()?;
    }
    // SR-E1: --seed-from replaces the seed launch, so not its options.
    if cfg.seed_from.is_some() {
        for (set, flag) in [
            (cfg.seed_session.is_some(), "--seed-session"),
            (cfg.startup_page.is_some(), "--startup-page"),
            (cfg.resume_session_once, "--resume-session-once"),
            (cfg.seed_exit.is_some(), "--seed-exit"),
        ] {
            if set {
                return Err(format!("--seed-from carries an earlier run's seed: it cannot be combined with {flag}"));
            }
        }
    }
    // SR-O9: the purge belongs to the session relaunches (--session-seq: +purge).
    if cfg.session_relaunch_purge && cfg.session_relaunch.is_none() {
        return Err("--session-relaunch-purge requires --session-relaunch (with --session-seq: the +purge step mod)".to_string());
    }
    // SR-B3: --seed-session (or SR-E1 --seed-from) and its options, --session-seq.
    if cfg.seed_session.is_none() && cfg.seed_from.is_none() {
        for (set, flag) in [
            (cfg.startup_page.is_some(), "--startup-page"),
            (cfg.resume_session_once, "--resume-session-once"),
            (cfg.seed_exit.is_some(), "--seed-exit"),
            (cfg.session_seq.is_some(), "--session-seq"),
            (cfg.session_relaunch.is_some(), "--session-relaunch"),
        ] {
            if set {
                return Err(format!("{flag} requires --seed-session (or --seed-from)"));
            }
        }
    } else if cfg.session_seq.is_none() {
        // SR-D1: a seeded sweep, on every non-staged sweep path.
        for (set, flag) in [
            (cfg.staged && cfg.chain.is_none(), "--staged without --chain (no non-staged updater run to seed before)"),
            (cfg.session_launch.is_some(), "--session-launch"),
            (cfg.swap_test, "--swap-test"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.classify.is_some(), "--classify"),
            (cfg.profile_status.is_some(), "--profile-status"),
            (cfg.relaunch.is_some(), "--relaunch"),
            (cfg.prepare_only, "--prepare-only"),
        ] {
            if set {
                let seed = if cfg.seed_from.is_some() { "--seed-from" } else { "--seed-session" };
                return Err(format!("{seed} (a seeded sweep) cannot be combined with {flag}"));
            }
        }
    } else if cfg.session_relaunch.is_some() {
        return Err("--session-relaunch is for a seeded sweep, not --session-seq (use its steps instead)".to_string());
    }
    // SR-E1: the carried seed's URLs point at its run's marker port; adopt it
    // when no --marker-port is given (and it is free), warn when they differ.
    if let Some(src) = &cfg.seed_from {
        let seed_port = session_seq::seed_record_port(src)?;
        match cfg.marker_port {
            Some(p) if p != seed_port => println!(
                "warning: --seed-from: --marker-port {p} is not the seed's port {seed_port}: restored tabs will not \
reach the marker (launch verdicts NOT-RESTORED); the on-disk seed verdicts still work"
            ),
            Some(_) => {}
            None => match std::net::TcpListener::bind(("127.0.0.1", seed_port)) {
                Ok(probe) => {
                    drop(probe);
                    updater::set_marker_port(seed_port);
                    updater::marker_port()?;
                    println!("--seed-from: marker listener on the seed's port {seed_port} (no --marker-port given)");
                }
                Err(e) => println!(
                    "warning: --seed-from: the seed's marker port {seed_port} is taken ({e}); an ephemeral port is \
used, so restored tabs will not reach the marker (the on-disk seed verdicts still work)"
                ),
            },
        }
    }
    if cfg.session_seq.is_some() {
        for (set, flag) in [
            (cfg.session_launch.is_some(), "--session-launch"),
            (cfg.swap_test, "--swap-test"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.classify.is_some(), "--classify"),
            (cfg.profile_status.is_some(), "--profile-status"),
            (cfg.relaunch.is_some(), "--relaunch"),
            (cfg.prepare_only, "--prepare-only"),
            (cfg.install_root.is_some(), "--install-root"),
        ] {
            if set {
                return Err(format!("--session-seq cannot be combined with {flag}"));
            }
        }
    }
    if cfg.session_launch.is_some() {
        for (set, flag) in [
            (cfg.swap_test, "--swap-test"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.classify.is_some(), "--classify"),
            (cfg.profile_status.is_some(), "--profile-status"),
            (cfg.relaunch.is_some(), "--relaunch"),
            (cfg.prepare_only, "--prepare-only"),
            (cfg.install_root.is_some(), "--install-root"),
        ] {
            if set {
                return Err(format!("--session-launch cannot be combined with {flag}"));
            }
        }
    }
    // SR-C1: --mix builds a tree for `mix` steps, or alone with --prepare-only.
    let mix_steps = cfg.session_seq.as_ref().is_some_and(|s| s.iter().any(|s| s.tree == session_seq::StepTree::Mix));
    if cfg.mix.is_some() {
        if !cfg.prepare_only && !mix_steps {
            return Err("--mix needs --prepare-only (just build the tree) or a --session-seq `mix` step".to_string());
        }
        for (set, flag) in [
            (cfg.session_launch.is_some(), "--session-launch"),
            (cfg.swap_test, "--swap-test"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.classify.is_some(), "--classify"),
            (cfg.profile_status.is_some(), "--profile-status"),
            (cfg.relaunch.is_some(), "--relaunch"),
        ] {
            if set {
                return Err(format!("--mix cannot be combined with {flag}"));
            }
        }
    } else if mix_steps {
        return Err("--session-seq: a `mix` step needs --mix FILE,...".to_string());
    }
    if !mozilla::VALID_PLATFORMS.contains(&cfg.platform.as_str()) {
        return Err(format!(
            "this harness is Windows-only (it spawns .exe files); platform must be one of {:?}",
            mozilla::VALID_PLATFORMS
        ));
    }

    if let Some(ref p) = cfg.custom_updater {
        if !p.exists() {
            return Err(format!("--custom-updater path does not exist: {}", p.display()));
        }
    }

    if cfg.force_fail_before.is_some() && cfg.force_fail_after.is_some() {
        return Err("--force-fail-before and --force-fail-after are mutually exclusive".to_string());
    }
    // H1: manifest edits re-write the MAR, whose signature a stock updater refuses.
    let has_manifest_edit =
        !cfg.manifest_insert.is_empty() || cfg.manifest_file.is_some() || cfg.manifest_variant.is_some();
    if has_manifest_edit && cfg.custom_updater.is_none() && !cfg.expect_signature_failure {
        return Err(
            "--manifest-insert-after-type / --manifest-file / --manifest-variant require --custom-updater \
             (the stock updater refuses a re-written MAR's signature), or --expect-signature-failure \
             (the M0 negative control)"
                .to_string(),
        );
    }
    if let Some(p) = &cfg.manifest_file {
        if !p.is_file() {
            return Err(format!("--manifest-file: not a file: {}", p.display()));
        }
    }
    if let Some(v) = cfg.manifest_variant {
        v.check_kind(cfg.complete_update, "--manifest-variant")?;
        if v == ManifestVariant::Mcl && (!cfg.apply_first.is_empty() || !cfg.apply_last.is_empty()) {
            return Err("--manifest-variant MCL sets its own --apply-first / --apply-last".to_string());
        }
        if v.is_mx() && (cfg.tc_partial || cfg.manifest_file.is_some()) {
            return Err(format!("--manifest-variant {} cannot be combined with --tc-partial / --manifest-file", v.label()));
        }
        if v == ManifestVariant::Mxck && cfg.chain.is_some() {
            return Err(
                "--manifest-variant MXCK cannot be combined with --chain (its TO precomplete replaces the TO reference's \
                 for the whole run)"
                    .to_string(),
            );
        }
    }
    if cfg.from_precomplete_no_exe {
        for (set, flag) in [
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.lock_test, "--lock-test"),
            (cfg.swap_test, "--swap-test"),
        ] {
            if set {
                return Err(format!("--from-precomplete-no-exe cannot be combined with {flag}"));
            }
        }
    }
    if cfg.custom_updater_inplace {
        if cfg.custom_updater.is_none() || !cfg.complete_update {
            return Err(
                "--custom-updater-inplace requires --custom-updater and --complete-update (a partial patches \
                 updater.exe, and its source check would fail on the custom build)"
                    .to_string(),
            );
        }
        if cfg.interrupt_test {
            return Err("--custom-updater-inplace cannot be combined with --interrupt-test".to_string());
        }
    }
    if cfg.expect_signature_failure {
        let rewrites = has_manifest_edit
            || !cfg.apply_first.is_empty()
            || !cfg.apply_last.is_empty()
            || cfg.force_fail_before.is_some()
            || cfg.force_fail_after.is_some();
        if !rewrites {
            return Err(
                "--expect-signature-failure needs a re-written MAR (--manifest-variant, --manifest-insert-after-type, \
                 --manifest-file, --apply-first/--apply-last or --force-fail-*)"
                    .to_string(),
            );
        }
        for (set, flag) in [
            (cfg.custom_updater.is_some(), "--custom-updater (the control is for the stock updater)"),
            (cfg.pause_at.is_some(), "--pause-at"),
            (cfg.kill_at_discard.is_some(), "--kill-at-discard"),
            (cfg.staged, "--staged"),
            (cfg.chain.is_some(), "--chain"),
            (cfg.stray_before, "--stray-before"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.scanner.is_some(), "--scanner"),
            (cfg.windbgx, "--windbgx"),
        ] {
            if set {
                return Err(format!("--expect-signature-failure cannot be combined with {flag}"));
            }
        }
    }
    // G12: --probe-open / --hold-at-trigger replace the stray at the pause.
    let pause_action = cfg.probe_open.is_some() || cfg.hold_at_trigger.is_some();
    // H4-run: --pause-at commit:FILE --hold-draft --no-stray is a pure
    // EXECUTE-failure injection (Fe), with no stray at the pause.
    let pure_hold = cfg.no_stray && cfg.hold_draft && matches!(cfg.pause_at, Some(updater::PauseAt::Commit(_)));
    if pause_action && cfg.pause_at.is_none() {
        return Err("--probe-open / --hold-at-trigger require --pause-at (they act at the pause)".to_string());
    }
    if cfg.pause_at.is_some() {
        for (set, flag) in [
            (cfg.windbgx, "--windbgx"),
            (cfg.lock_test, "--lock-test"),
            (
                cfg.no_stray && !pause_action && !pure_hold,
                "--no-stray (unless --probe-open / --hold-at-trigger replace the stray, or commit:FILE --hold-draft)",
            ),
        ] {
            if set {
                return Err(format!("--pause-at cannot be combined with {flag}"));
            }
        }
        if (pause_action || cfg.no_stray) && cfg.stray_exit.is_some() {
            return Err(
                "--stray-exit needs a stray at the pause; --probe-open / --hold-at-trigger / --no-stray launch none"
                    .to_string(),
            );
        }
        if cfg.stray_before && !pause_action {
            return Err(
                "--stray-before with --pause-at needs --probe-open or --hold-at-trigger (no second stray at the pause)"
                    .to_string(),
            );
        }
    } else if cfg.stray_exit.is_some() {
        return Err("--stray-exit requires --pause-at".to_string());
    }
    // SR-D2: --stray-visible and the session exits.
    if cfg.stray_visible && (cfg.pause_at.is_none() || pause_action || cfg.no_stray) {
        return Err("--stray-visible needs --pause-at with a stray (not --no-stray / --probe-open / --hold-at-trigger)".to_string());
    }
    if cfg.stray_write_any && cfg.stray_exit.and_then(updater::StrayExit::session_end).is_none() {
        return Err("--stray-write-any needs --stray-exit kill-after-write|close".to_string());
    }
    crate::stray_session::set_write_any(cfg.stray_write_any);
    if cfg.startup_crashes.is_some()
        && !(cfg.relaunch_check
            || cfg.relaunch.is_some()
            || cfg.verify
            || cfg.interrupt_test
            || cfg.swap_test
            || cfg.stray_exit.and_then(updater::StrayExit::session_end).is_some())
    {
        return Err(
            "--startup-crashes needs a followed launch: --relaunch-check, --relaunch, --swap-test, --verify, --interrupt-test or --stray-exit kill-after-write|close"
                .to_string(),
        );
    }
    crate::launch_tree::set_startup_crashes(cfg.startup_crashes);
    if cfg.stray_exit == Some(updater::StrayExit::Close) && !cfg.stray_visible {
        return Err("--stray-exit close needs --stray-visible (WM_CLOSE on the stray's window)".to_string());
    }
    if cfg.callback_remote
        && (cfg.stray_visible || cfg.stray_exit.and_then(updater::StrayExit::session_end).is_some())
    {
        return Err("--stray-visible / --stray-exit kill-after-write|close cannot be combined with --callback-remote".to_string());
    }
    if cfg.stray_before {
        for (set, flag) in [
            (cfg.no_stray, "--no-stray"),
            (cfg.staged, "--staged"),
            (cfg.kill_at_discard.is_some(), "--kill-at-discard"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.windbgx, "--windbgx"),
            (cfg.launch_during.is_some(), "--launch-during"),
            (cfg.simulate_removefile, "--simulate-removefile"),
            (cfg.callback && cfg.callback_profile == updater::CallbackProfile::Same, "--callback-profile same"),
        ] {
            if set {
                return Err(format!(
                    "--stray-before cannot be combined with {flag} (it runs one stray, on ffprofile/, from \
                     before the updater starts to its exit, and no other)"
                ));
            }
        }
    }
    if cfg.callback_remote {
        if !cfg.callback || cfg.callback_profile != updater::CallbackProfile::Same {
            return Err("--callback-remote requires the callback with --callback-profile same".to_string());
        }
        for (set, flag) in [
            (cfg.staged, "--staged"),
            (cfg.chain.is_some(), "--chain"),
            (cfg.kill_at_discard.is_some(), "--kill-at-discard"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.swap_test, "--swap-test"),
            (cfg.windbgx, "--windbgx"),
        ] {
            if set {
                return Err(format!("--callback-remote cannot be combined with {flag} (sweep attempts with a watched callback only)"));
            }
        }
    }
    if cfg.callback_visible {
        if !cfg.callback || cfg.callback_profile != updater::CallbackProfile::Same {
            return Err("--callback-visible requires the callback with --callback-profile same".to_string());
        }
        if cfg.seed_session.is_none() && cfg.seed_from.is_none() {
            return Err("--callback-visible needs a seeded profile (--seed-session or --seed-from): it is a session launch".to_string());
        }
        let stray_alive = if cfg.pause_at.is_some() {
            !(pause_action || cfg.no_stray)
                && matches!(cfg.stray_exit, None | Some(updater::StrayExit::Keep))
        } else {
            !cfg.no_stray
        };
        if stray_alive {
            return Err(
                "--callback-visible needs no stray alive at the callback (same profile): --no-stray, or --pause-at with \
                 --stray-exit kill|kill-after-write|close (or --probe-open / --hold-at-trigger)"
                    .to_string(),
            );
        }
        for (set, flag) in [
            (cfg.callback_remote, "--callback-remote"),
            (cfg.stray_before, "--stray-before"),
            (cfg.staged, "--staged"),
            (cfg.chain.is_some(), "--chain"),
            (cfg.kill_at_discard.is_some(), "--kill-at-discard"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.swap_test, "--swap-test"),
            (cfg.windbgx, "--windbgx"),
        ] {
            if set {
                return Err(format!("--callback-visible cannot be combined with {flag}"));
            }
        }
    }
    if cfg.callback_exit.is_some() && !cfg.callback_visible {
        return Err("--callback-exit needs --callback-visible".to_string());
    }
    if cfg.relaunch_visible && !cfg.relaunch_check && cfg.relaunch.is_none() {
        return Err("--relaunch-visible requires --relaunch-check or --relaunch <RUN>".to_string());
    }
    if let Some(spec) = &cfg.relaunch_click {
        if !cfg.relaunch_visible {
            return Err("--relaunch-click requires --relaunch-visible (the button is in the visible downgrade window)".to_string());
        }
        uia::set_relaunch_click(spec.clone());
    }
    if cfg.hold_draft && !matches!(cfg.pause_at, Some(updater::PauseAt::Commit(_))) {
        return Err("--hold-draft requires --pause-at commit:<FILE>".to_string());
    }
    if !cfg.stale_backups.is_empty() || cfg.block_draft.is_some() || !cfg.corrupt_sources.is_empty() {
        for (set, flag) in [(cfg.lock_test, "--lock-test"), (cfg.interrupt_test, "--interrupt-test"), (cfg.windbgx, "--windbgx")] {
            if set {
                return Err(format!("--stale-backup / --block-draft / --corrupt-source cannot be combined with {flag}"));
            }
        }
    }
    // With --chain, --block-draft / --corrupt-source are step-2 triggers, so
    // what matters is whether step 2's MAR is complete.
    // (--chain-next: the triggers belong to step 3, a partial.)
    let corrupt_mar_complete = match &cfg.chain {
        _ if cfg.chain_next_same() => cfg.complete_update,
        _ if cfg.chain_next.is_some() => false,
        None | Some(ChainMode::Same) => cfg.complete_update,
        Some(ChainMode::Complete) => true,
        Some(ChainMode::Next(_)) => false,
    };
    if !cfg.corrupt_sources.is_empty() && corrupt_mar_complete {
        return Err(format!(
            "--corrupt-source cannot be combined with {} (a complete MAR has no `patch` instruction, so no source check)",
            if cfg.chain.is_some() { "a complete step-2 MAR" } else { "--complete-update" }
        ));
    }
    if cfg.chain_next.is_some() {
        if !matches!(cfg.chain, Some(ChainMode::Same | ChainMode::Complete)) {
            return Err("--chain-next requires --chain same|complete (step 3 follows step 2)".to_string());
        }
        if cfg.nightly && !cfg.chain_next_same() {
            return Err("--chain-next <TO>-<TO2> is not supported in nightly mode".to_string());
        }
        if !cfg.chain_next_same() && cfg.chain_next_from.as_deref() != Some(cfg.to.as_str()) {
            return Err(format!(
                "--chain-next {}-...: the first version must be --to ({})",
                cfg.chain_next_from.as_deref().unwrap_or(""),
                cfg.to
            ));
        }
    }
    // O28: step 3's own updater, and step 2 killed like step 1.
    if let Some(p) = &cfg.chain_next_custom_updater {
        if cfg.chain_next.is_none() {
            return Err("--chain-next-custom-updater needs --chain-next (it is step 3's updater)".to_string());
        }
        if !p.is_file() {
            return Err(format!("--chain-next-custom-updater path does not exist: {}", p.display()));
        }
    }
    if cfg.chain_next_same() && has_manifest_edit && cfg.chain_next_custom_updater.is_none() {
        return Err(
            "--chain-next same re-applies step 1's re-written MAR: add --chain-next-custom-updater (the installed \
             updater refuses its signature)"
                .to_string(),
        );
    }
    if cfg.chain_kill_at_discard.is_some() {
        if cfg.chain_next.is_none() {
            return Err("--chain-kill-at-discard needs --chain-next (a step 3 after the killed step 2)".to_string());
        }
        if cfg.staged {
            return Err("--chain-kill-at-discard: not with --staged (a staged step 2 creates no backups)".to_string());
        }
    }
    if cfg.chain_genuine && !matches!(cfg.chain, Some(ChainMode::Same)) {
        return Err(
            "--chain-manifest-variant genuine needs --chain same (--chain complete / --chain-mar already apply a genuine MAR)"
                .to_string(),
        );
    }
    if cfg.chain_custom_updater.is_some() || cfg.chain_manifest_variant.is_some() {
        if cfg.chain.is_none() || cfg.chain_next.is_some() {
            return Err(
                "--chain-custom-updater / --chain-manifest-variant apply to step 2: they need --chain / --chain-mar \
                 and not --chain-next"
                    .to_string(),
            );
        }
        if cfg.chain_manifest_variant.is_some() && cfg.chain_custom_updater.is_none() {
            return Err(
                "--chain-manifest-variant requires --chain-custom-updater (the installed updater refuses a \
                 re-written MAR's signature)"
                    .to_string(),
            );
        }
        if cfg.staged {
            return Err("--chain-custom-updater / --chain-manifest-variant: not with --staged".to_string());
        }
        if let Some(p) = &cfg.chain_custom_updater {
            if !p.is_file() {
                return Err(format!("--chain-custom-updater path does not exist: {}", p.display()));
            }
        }
        let step2_complete = match &cfg.chain {
            Some(ChainMode::Complete) => true,
            Some(ChainMode::Same) => cfg.complete_update,
            _ => false,
        };
        if let Some(v) = cfg.chain_manifest_variant {
            v.check_kind(step2_complete, "--chain-manifest-variant")?;
            if v == ManifestVariant::Mxck {
                return Err("--chain-manifest-variant: MXCK is not supported (MX or MXC)".to_string());
            }
            // MX/MXC ship the TO firefox.exe; a --chain-mar step 2 goes to TO2.
            if v.is_mx() && matches!(cfg.chain, Some(ChainMode::Next(_))) {
                return Err(format!("--chain-manifest-variant {} needs --chain same|complete (its firefox.exe entries are TO's)", v.label()));
            }
        }
    }
    // J1 step 4: step 1 may run a --custom-updater on a re-written MAR; then
    // `--chain same` re-applies that MAR, which the installed (stock) updater
    // refuses, so step 2 needs --chain-custom-updater.
    if matches!(cfg.chain, Some(ChainMode::Same))
        && has_manifest_edit
        && cfg.chain_manifest_variant.is_none()
        && !cfg.chain_genuine
        && cfg.chain_custom_updater.is_none()
    {
        return Err(
            "--chain same re-applies step 1's re-written MAR: add --chain-custom-updater (the installed updater refuses \
             its signature)"
                .to_string(),
        );
    }
    if let Some(chain) = &cfg.chain {
        if cfg.kill_at_discard.is_none() {
            return Err("--chain / --chain-mar require --kill-at-discard (step 1 is a killed update)".to_string());
        }
        // --staged with --chain: step 2 is staged. A staged last step has no
        // DRAFT phase (see the --staged checks below).
        if cfg.staged && cfg.chain_next.is_none() && cfg.block_draft.is_some() {
            return Err(
                "--block-draft cannot apply to a staged step 2 (staging has no DRAFT phase; use --corrupt-source, \
                 or --chain-next for a non-staged step 3)"
                    .to_string(),
            );
        }
        if let ChainMode::Next(_) = chain {
            if cfg.nightly {
                return Err("--chain-mar is not supported in nightly mode".to_string());
            }
            if cfg.chain_mar_from.as_deref() != Some(cfg.to.as_str()) {
                return Err(format!(
                    "--chain-mar {}-...: the first version must be --to ({})",
                    cfg.chain_mar_from.as_deref().unwrap_or(""),
                    cfg.to
                ));
            }
        }
    }
    if cfg.kill_at_discard.is_some() {
        for (set, flag) in [
            (cfg.pause_at.is_some(), "--pause-at"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.windbgx, "--windbgx"),
            (cfg.hold.is_some(), "--hold"),
            // With --chain these are step 2's triggers.
            (cfg.block_draft.is_some() && cfg.chain.is_none(), "--block-draft"),
            (!cfg.corrupt_sources.is_empty() && cfg.chain.is_none(), "--corrupt-source"),
            (cfg.launch_during.is_some(), "--launch-during"),
            (cfg.simulate_removefile, "--simulate-removefile"),
        ] {
            if set {
                return Err(format!(
                    "--kill-at-discard cannot be combined with {flag} (it needs an update that succeeds \
                     up to Finish, and launches no stray)"
                ));
            }
        }
    }
    // --staged with --chain (G9-run): step 2 is staged, step 1 is the
    // --kill-at-discard update (validated above).
    if cfg.staged && cfg.chain.is_none() {
        for (set, flag) in [
            (cfg.pause_at.is_some(), "--pause-at"),
            (cfg.kill_at_discard.is_some(), "--kill-at-discard (--staged needs --chain there: a staged step 2)"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.windbgx, "--windbgx"),
            (cfg.hold.is_some(), "--hold"),
            // Staged sessions skip DRAFT (Draft() returns at once when
            // sStagedUpdate) and create no backups, so a held draft is inert.
            (cfg.block_draft.is_some(), "--block-draft (staging has no DRAFT phase; use --corrupt-source)"),
            (cfg.launch_during.is_some(), "--launch-during"),
            (cfg.simulate_removefile, "--simulate-removefile"),
        ] {
            if set {
                return Err(format!(
                    "--staged cannot be combined with {flag} (the staging updater works on a copy \
                     in install\\updated\\ and no stray is launched)"
                ));
            }
        }
    }
    if cfg.hold.is_some() && cfg.lock_test {
        return Err("--hold cannot be combined with --lock-test (which holds its own files)".to_string());
    }
    if cfg.scanner.is_none() && (cfg.scanner_share != scanner::Share::Read || cfg.scanner_retry > 0) {
        return Err("--scanner-share / --scanner-retry need --scanner".to_string());
    }
    if cfg.scanner.is_some() {
        for (set, flag) in [
            (cfg.staged, "--staged"),
            (cfg.chain.is_some(), "--chain / --chain-mar"),
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.windbgx, "--windbgx"),
        ] {
            if set {
                return Err(format!(
                    "--scanner cannot be combined with {flag} (it watches the one non-staged updater run of a sweep attempt)"
                ));
            }
        }
    }

    if cfg.fill_slack != 0 && cfg.fill_to.is_none() {
        return Err("--fill-slack requires --fill-to".to_string());
    }
    if cfg.fill_to.is_some() {
        if cfg.install_root.is_none() {
            return Err("--fill-to requires --install-root (the filler fills the install volume, never the repo's)".to_string());
        }
        for (set, flag) in [
            (cfg.staged, "--staged (staging first writes a whole copy of the install to install\\updated\\)"),
            (cfg.chain.is_some(), "--chain / --chain-mar"),
        ] {
            if set {
                return Err(format!("--fill-to cannot be combined with {flag}"));
            }
        }
    }
    if cfg.install_root.is_some() {
        for (set, flag) in [
            (cfg.lock_test, "--lock-test"),
            (cfg.interrupt_test, "--interrupt-test"),
            (cfg.swap_test, "--swap-test"),
            (cfg.classify.is_some(), "--classify"),
            (cfg.profile_status.is_some(), "--profile-status"),
            (cfg.relaunch.is_some(), "--relaunch"),
        ] {
            if set {
                return Err(format!("--install-root cannot be combined with {flag} (it is for the sweep's attempts)"));
            }
        }
    }

    // SR-E2: --profile-root / --fill-profile, --session-seq only.
    if cfg.fill_profile.is_some() && cfg.profile_root.is_none() {
        return Err("--fill-profile requires --profile-root (the filler fills the profile volume, never the repo's)".to_string());
    }
    if cfg.seed_pad && cfg.session_seq.is_none() {
        return Err("--seed-pad is for a --session-seq run".to_string());
    }
    if cfg.profile_root.is_some() && cfg.session_seq.is_none() {
        return Err("--profile-root is for a --session-seq run (sweep attempts keep their profiles in work\\<run>\\)".to_string());
    }

    let root = std::env::current_dir().map_err(|e| format!("cwd: {e}"))?;
    let downloads = root.join("downloads");
    let install_base_root = root.join("install-base");
    let work = root.join("work");

    // --- --profile-root (SR-E2): absolute, canonical, outside work\ ---
    let mut profile_root_created = RemoveIfEmpty(None, "--profile-root");
    let profile_root_spec = match &cfg.profile_root {
        None => None,
        Some(dir) => {
            let (canon, created) = canonical_root(dir, &root, &work, "--profile-root")?;
            let (free, cluster, volume) = updater::volume_space(&canon)?;
            println!(
                "--profile-root: {} (volume {volume}, {} free, cluster {cluster} bytes)",
                canon.display(),
                updater::mb(free)
            );
            if created {
                profile_root_created.0 = Some(canon.clone());
            }
            Some(profile_root::ProfileRootSpec { root: canon, fill: cfg.fill_profile })
        }
    };

    // --- --install-root (I1): absolute and canonical (the updater refuses a
    // path that canonicalizes differently), outside work\ ---
    let mut install_root_created = RemoveIfEmpty(None, "--install-root");
    if let Some(dir) = &cfg.install_root {
        let (canon, created) = canonical_root(dir, &root, &work, "--install-root")?;
        let (free, cluster, volume) = updater::volume_space(&canon)?;
        println!(
            "--install-root: {} (volume {volume}, {} free, cluster {cluster} bytes)",
            canon.display(),
            updater::mb(free)
        );
        if created {
            install_root_created.0 = Some(canon.clone());
        }
        updater::set_install_root(canon);
    }
    if cfg.callback_remote {
        updater::set_callback_remote(true);
    }
    if cfg.callback_visible {
        updater::set_callback_visible(true);
    }
    if let Some(e) = cfg.callback_exit {
        updater::set_callback_exit(e);
    }

    let channel_id = if cfg.nightly {
        "firefox-mozilla-central"
    } else {
        mozilla::release_channel(&cfg.from, &cfg.to)?
    };

    if cfg.nightly {
        if cfg.from_version.as_ref().or(cfg.version.as_ref()).is_none()
            || cfg.to_version.as_ref().or(cfg.version.as_ref()).is_none()
        {
            return Err("--nightly requires --version <VER> (e.g. 155.0a1), or --from-version \
                        and --to-version for a pair across a merge day"
                .to_string());
        }
        mozilla::validate_build_id(&cfg.from).map_err(|e| format!("--from: {e}"))?;
        mozilla::validate_build_id(&cfg.to).map_err(|e| format!("--to: {e}"))?;
        if cfg.tc_partial {
            return Err("--tc-partial is not supported in nightly mode".to_string());
        }
        if cfg.candidates.is_some() {
            return Err("--candidates is not supported in nightly mode".to_string());
        }
    }
    if cfg.candidates.is_some() && cfg.tc_partial {
        return Err("--candidates cannot be combined with --tc-partial".to_string());
    }

    if !cfg.nightly && (cfg.from_version.is_some() || cfg.to_version.is_some()) {
        return Err("--from-version / --to-version need --nightly".to_string());
    }
    // Nightly versions per side (O2): `--from-version` / `--to-version`, else
    // `--version`. The partial MAR is named after the TO version.
    let fnv = cfg.from_version.as_deref().or(cfg.version.as_deref());
    let tnv = cfg.to_version.as_deref().or(cfg.version.as_deref());

    // Cache key of everything TO-side (complete + partial MAR, reference base,
    // manifest): `157.0-build1` with --candidates, so a later `releases/` run
    // never silently reuses a candidate build (or vice versa).
    let to_key = match cfg.candidates {
        Some(n) => format!("{}-build{n}", cfg.to),
        None => cfg.to.clone(),
    };

    let (from_label, to_label) = if cfg.nightly {
        (
            format!("nightly {} ({})", fnv.unwrap(), cfg.from),
            format!("nightly {} ({})", tnv.unwrap(), cfg.to),
        )
    } else {
        (cfg.from.clone(), to_key.clone())
    };

    let from_complete_url = if cfg.nightly {
        mozilla::nightly_complete_mar_url(&cfg.from, fnv.unwrap(), &cfg.platform)
    } else {
        mozilla::complete_mar_url(&cfg.from, &cfg.platform, None)
    };
    let from_complete_mar = downloads.join(if cfg.nightly {
        format!("firefox-nightly-{}.complete.mar", cfg.from)
    } else {
        format!("firefox-{}.complete.mar", cfg.from)
    });

    let to_complete_url = if cfg.nightly {
        mozilla::nightly_complete_mar_url(&cfg.to, tnv.unwrap(), &cfg.platform)
    } else {
        mozilla::complete_mar_url(&cfg.to, &cfg.platform, cfg.candidates)
    };
    let to_complete_mar = downloads.join(if cfg.nightly {
        format!("firefox-nightly-{}.complete.mar", cfg.to)
    } else {
        format!("firefox-{}.complete.mar", to_key)
    });

    let install_base_path = if cfg.nightly {
        install_base_root.join(format!("firefox-nightly-{}", cfg.from))
    } else {
        install_base_root.join(format!("firefox-{}", cfg.from))
    };
    let to_base = if cfg.nightly {
        install_base_root.join(format!("firefox-nightly-{}", cfg.to))
    } else {
        install_base_root.join(format!("firefox-{}", to_key))
    };
    let from_manifest_path = if cfg.nightly {
        install_base_root.join(format!("firefox-nightly-{}.manifest.tsv", cfg.from))
    } else {
        install_base_root.join(format!("firefox-{}.manifest.tsv", cfg.from))
    };
    let to_manifest_path = if cfg.nightly {
        install_base_root.join(format!("firefox-nightly-{}.manifest.tsv", cfg.to))
    } else {
        install_base_root.join(format!("firefox-{}.manifest.tsv", to_key))
    };

    let agent = mozilla::build_agent();

    let update_kind = if cfg.complete_update { "complete" } else { "partial" };
    println!("== Preparing assets: {} -> {} ({}, {} update) ==", from_label, to_label, cfg.platform, update_kind);
    if let Some(ref p) = cfg.custom_updater {
        println!("Custom updater (will run as updater-custom.exe): {}", p.display());
    }
    println!("Complete MAR (signed {} base):", from_label);
    println!("  {from_complete_url}");
    mozilla::download(&agent, &from_complete_url, &from_complete_mar)?;

    println!("Extracting signed install base from complete MAR ...");
    mar::build_signed_base(&from_complete_mar, &install_base_path, channel_id)?;
    println!("  signed base ready: {}", install_base_path.display());

    // --- 2. Download the update MAR + to reference MAR --------------------
    let mar_file;
    if cfg.complete_update {
        println!("Complete MAR (signed {} target, used as update + reference):", to_label);
        println!("  {to_complete_url}");
        mozilla::download(&agent, &to_complete_url, &to_complete_mar)?;
        mar_file = to_complete_mar.clone();
    } else if cfg.tc_partial {
        let mar_url = "https://firefox-ci-tc.services.mozilla.com/api/queue/v1/task/NmZtQ7EAQ_qhCy4NUSDz2A/runs/0/artifacts/public%2Fbuild%2F152.0.6-153.0-win64-en-US.partial-firefox-exe-last-v2.mar";
        println!("Partial MAR ({} -> {}, Taskcluster artifact):", from_label, to_label);
        println!("  {mar_url}");
        mar_file = downloads.join(format!("firefox-{}-{}.partial-tc.mar", cfg.from, cfg.to));
        mozilla::download(&agent, mar_url, &mar_file)?;
    } else {
        let (mar_url, mar_filename) = if cfg.nightly {
            (
                mozilla::nightly_partial_mar_url(&cfg.from, &cfg.to, tnv.unwrap(), &cfg.platform),
                format!("firefox-nightly-{}-{}.partial.mar", cfg.from, cfg.to),
            )
        } else {
            (
                mozilla::partial_mar_url(&cfg.from, &cfg.to, &cfg.platform, cfg.candidates),
                format!("firefox-{}-{}.partial.mar", cfg.from, to_key),
            )
        };
        println!("Partial MAR ({} -> {}):", from_label, to_label);
        println!("  {mar_url}");
        mar_file = downloads.join(mar_filename);
        mozilla::download(&agent, &mar_url, &mar_file)?;

        println!("Complete MAR (signed {} target, for content classification):", to_label);
        println!("  {to_complete_url}");
        mozilla::download(&agent, &to_complete_url, &to_complete_mar)?;
    }
    println!("Extracting signed {} target from complete MAR ...", to_label);
    mar::build_signed_base(&to_complete_mar, &to_base, channel_id)?;
    println!("  signed target ready: {}", to_base.display());

    // --- 2b. Sanity-check that each cached base is the version asked for ------
    // Betas and ESRs: application.ini carries the version without the suffix
    // (156.0b5 -> Version=156.0, 153.3.0esr -> Version=153.3.0).
    let app_ver = mozilla::app_version;
    let (from_expected, to_expected) = if cfg.nightly {
        (("--from", fnv.unwrap(), cfg.from.as_str()), ("--to", tnv.unwrap(), cfg.to.as_str()))
    } else {
        (("--from", app_ver(&cfg.from), ""), ("--to", app_ver(&cfg.to), ""))
    };
    for (tree, (flag, want_version, want_build_id)) in
        [(&install_base_path, from_expected), (&to_base, to_expected)]
    {
        let (version, build_id) = mar::app_version(tree)?;
        println!("  {flag} base {}: Version={version} BuildID={build_id}", tree.display());
        if version != want_version || (!want_build_id.is_empty() && build_id != want_build_id) {
            let want = if want_build_id.is_empty() {
                format!("Version={want_version}")
            } else {
                format!("Version={want_version} BuildID={want_build_id}")
            };
            return Err(format!(
                "{flag} base {} is Version={version} BuildID={build_id}, expected {want}; \
                 delete it to force re-extraction",
                tree.display()
            ));
        }
    }

    // --- 2c. Fingerprint both reference trees (cached beside install-base) ----
    println!("Fingerprinting reference trees for content-based classification ...");
    let from_manifest = manifest::Manifest::load_or_build(
        &install_base_path,
        &from_manifest_path,
    )?;
    let to_manifest = manifest::Manifest::load_or_build(
        &to_base,
        &to_manifest_path,
    )?;
    // H1: update_telemetry.json: written by 157+ updaters after a success (bug 2063316).
    let mut classify_ignore_vec: Vec<&str> = vec!["update_telemetry.json"];
    if cfg.custom_updater.is_some() {
        classify_ignore_vec.push("updater-custom.exe");
    }
    if cfg.force_fail_before.is_some() || cfg.force_fail_after.is_some() {
        classify_ignore_vec.push("WILLFAIL");
    }
    let classify_ignore: &[&str] = &classify_ignore_vec;

    // --- SR-C1: --mix, FROM with some files from TO (pristine references) ---
    let mix_install: Option<PathBuf> = match &cfg.mix {
        None => None,
        Some(given) => {
            let files = mix::expand(given, &from_manifest, &to_manifest)?;
            let name = |p: &Path| {
                let n = p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                n.strip_prefix("firefox-").map(str::to_string).unwrap_or(n)
            };
            std::fs::create_dir_all(&work).map_err(|e| format!("create {}: {e}", work.display()))?;
            println!("\n== --mix (SR-C1): {} with {} file(s) from {} ==", from_label, files.len(), to_label);
            let info = mix::build_mix(
                &work,
                &name(&install_base_path),
                &name(&to_base),
                &install_base_path,
                &to_base,
                &from_manifest,
                &to_manifest,
                &files,
                given,
                &from_label,
                &to_label,
            )?;
            print!("{}", info.render(given, &from_label, &to_label));
            println!("  wrote {}", info.dir.join("file-status.txt").display());
            if !info.ok() {
                return Err(format!("--mix: {} is not the mix asked for (see its file-status.txt)", info.install.display()));
            }
            Some(info.install)
        }
    };

    // --- Diagnostic: classify an existing tree and stop ------------------
    if let Some(dir) = &cfg.classify {
        println!("\n== Classifying {} ==", dir.display());
        let report = from_manifest.classify(&to_manifest, dir, true, classify_ignore)?;
        let verdict = if report.is_damaged() {
            "DAMAGED (mixed-version and/or corrupt)"
        } else if report.is_clean_rolledback() {
            "clean rollback (uniformly the from version)"
        } else {
            "clean (uniformly the to version)"
        };
        println!(
            "  verdict: {verdict}\n  {} files at target, {} stale, {} corrupt, {} unchanged, {} destroyed",
            report.updated.len(),
            report.stale.len(),
            report.corrupt.len(),
            report.unchanged.len(),
            report.destroyed.len()
        );
        for f in &report.stale {
            println!("    STALE(from) : {f}");
        }
        for f in &report.corrupt {
            println!("    CORRUPT     : {f}");
        }
        for f in &report.destroyed {
            println!("    DESTROYED   : {f}");
        }
        // O12: residue, listed like the sweep report's BACKUP / DRAFT lines.
        let residue = |f: &str| if f.contains(' ') { format!("{f:?} (alias slot)") } else { f.to_string() };
        for f in &report.backups {
            println!("    BACKUP      : {}", residue(f));
        }
        for f in &report.drafts {
            println!("    DRAFT       : {}", residue(f));
        }
        let summary = dir.join("file-status.txt");
        match report.write_summary(&summary, &from_label, &to_label) {
            Ok(()) => println!("  wrote file-status summary: {}", summary.display()),
            Err(e) => eprintln!("  warning: could not write file-status summary: {e}"),
        }
        return Ok(if report.is_damaged() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    // FROM/TO stamps each reference firefox.exe writes into a profile.
    let expected = profile::ExpectedStamps::from_trees(&install_base_path, &to_base)?;

    // --- Diagnostic: profile verdict of an existing run dir and stop ------
    // Read-only: prints the report, writes nothing into the run dir.
    if let Some(dir) = &cfg.profile_status {
        println!("
== Profile status of {} ==", dir.display());
        let report = from_manifest.classify(&to_manifest, &dir.join("install"), false, classify_ignore)?;
        let pr = profile::ProfileReport::build(&dir.join("ffprofile"), &report, &expected);
        print!("{}", pr.render());
        return Ok(ExitCode::SUCCESS);
    }

    // SR-O23: a tree whose crashreporter.exe no switch reaches is refused
    // before any launch (without --crash-upload).
    if !cfg.prepare_only {
        crash_report::check_trees(&[("FROM", &expected.from.version), ("TO", &expected.to.version)])?;
    }

    // --- Diagnostic: relaunch <run>/install on a copy of <run>/ffprofile ---
    // The copy (work/relaunch-probe/) keeps the run dir's stamp untouched.
    if let Some(dir) = &cfg.relaunch {
        println!("
== Relaunch of {} on a copy of its ffprofile ==", dir.display());
        crash_report::check_install(&dir.join("install"), "--relaunch's tree")?; // SR-O24, before the copy
        let probe = work.join("relaunch-probe");
        if probe.exists() {
            std::fs::remove_dir_all(&probe).map_err(|e| format!("clean {}: {e}", probe.display()))?;
        }
        updater::copy_profile(&dir.join("ffprofile"), &probe)?;
        let r = updater::relaunch_on_profile_ui(&dir.join("install"), &probe, &[], None, cfg.relaunch_visible)?;
        print!("{}", r.render());
        let _ = std::fs::remove_dir_all(&probe);
        return Ok(ExitCode::SUCCESS);
    }

    // --- H1: --custom-updater-inplace: a FROM base whose updater.exe is the
    // custom build, and a FROM reference to match (a rollback that restores
    // it is then at-FROM, a success leaves the TO updater.exe) ---
    let mut from_manifest = from_manifest;
    let run_base: PathBuf = match &cfg.custom_updater {
        Some(custom) if cfg.custom_updater_inplace && !cfg.prepare_only && !cfg.swap_test => {
            let base = work.join(format!(
                "inplace-base-{}",
                install_base_path.file_name().map_or("from".into(), |n| n.to_string_lossy())
            ));
            if base.exists() {
                std::fs::remove_dir_all(&base).map_err(|e| format!("clean {}: {e}", base.display()))?;
            }
            println!("\n--custom-updater-inplace: FROM base with the custom updater.exe: {}", base.display());
            updater::copy_tree(&install_base_path, &base)?;
            std::fs::copy(custom, base.join("updater.exe"))
                .map_err(|e| format!("--custom-updater-inplace: copy {} over updater.exe: {e}", custom.display()))?;
            from_manifest.files.insert("updater.exe".to_string(), manifest::hash_file(custom)?);
            base
        }
        _ => install_base_path.clone(),
    };
    // --- J1: --from-precomplete-no-exe (X21): the FROM install as after one
    // MXCK-shipped release (its precomplete has no `remove "firefox.exe"`) ---
    let run_base: PathBuf = if cfg.from_precomplete_no_exe && !cfg.prepare_only {
        let base = if run_base == install_base_path {
            let b = work.join(format!(
                "precomplete-base-{}",
                install_base_path.file_name().map_or("from".into(), |n| n.to_string_lossy())
            ));
            if b.exists() {
                std::fs::remove_dir_all(&b).map_err(|e| format!("clean {}: {e}", b.display()))?;
            }
            updater::copy_tree(&install_base_path, &b)?;
            b
        } else {
            run_base
        };
        let p = base.join("precomplete");
        let text = std::fs::read_to_string(&p).map_err(|e| format!("--from-precomplete-no-exe: read {}: {e}", p.display()))?;
        let edited = precomplete_without_exe(&text, "--from-precomplete-no-exe (FROM)")?;
        std::fs::write(&p, &edited).map_err(|e| format!("--from-precomplete-no-exe: write {}: {e}", p.display()))?;
        from_manifest.files.insert("precomplete".to_string(), manifest::hash_bytes(edited.as_bytes()));
        println!(
            "\n--from-precomplete-no-exe: FROM base without `remove \"firefox.exe\"` in precomplete: {}",
            base.display()
        );
        base
    } else {
        run_base
    };
    // --- J1: MXCK installs its own TO precomplete: the TO reference follows ---
    let mut to_manifest = to_manifest;
    if cfg.manifest_variant == Some(ManifestVariant::Mxck) {
        let content = mxck_precomplete(&to_base)?;
        to_manifest.files.insert("precomplete".to_string(), manifest::hash_bytes(&content));
    }
    let to_manifest = to_manifest;
    let run_custom: Option<&std::path::Path> =
        if cfg.custom_updater_inplace { None } else { cfg.custom_updater.as_deref() };

    // --- G3: the environment, printed once and written into every attempt ---
    let env_src = if cfg.swap_test || cfg.session_launch.is_some() || cfg.session_seq.is_some() {
        env::UpdaterSource::None
    } else if let Some(ref p) = cfg.custom_updater {
        if cfg.custom_updater_inplace {
            env::UpdaterSource::CustomInPlace(p.clone())
        } else {
            env::UpdaterSource::Custom(p.clone())
        }
    } else {
        env::UpdaterSource::Stock(install_base_path.join("updater.exe"))
    };
    let probe_env = || env::Environment::probe(&env_src, &from_manifest, &to_manifest, &from_label, &to_label);
    if !cfg.prepare_only {
        println!("\n{}", probe_env().summary());
    }

    if cfg.swap_test {
        let swap = work.join(tagged(&cfg, "swap"));
        let code = swap_test(&swap, &install_base_path, &to_base, &expected)?;
        if let Some(w) = probe_env().write_into(&swap) {
            print!("{w}");
        }
        return Ok(code);
    }

    // --- SR-B2: session launches of the FROM tree (no updater, no race) ---
    if let Some(exits) = &cfg.session_launch {
        let dir = work.join(tagged(&cfg, "session-launch"));
        let code = session_launch::session_launch_test(&dir, &install_base_path, exits, cfg.session_urls)?;
        if let Some(w) = probe_env().write_into(&dir) {
            print!("{w}");
        }
        return Ok(code);
    }

    // --- SR-B3: a seeded profile and a launch sequence on it (no updater) ---
    if let (Some(steps), Some(source)) = (&cfg.session_seq, seed_source(cfg)) {
        let dir = session_seq::first_free_dir(&work, &tagged(cfg, "session"));
        let code = session_seq::session_seq(
            &dir,
            &install_base_path,
            &to_base,
            &from_label,
            &to_label,
            &source,
            steps,
            mix_install.as_deref(),
            profile_root_spec.as_ref(),
        )?;
        if let Some(w) = probe_env().write_into(&dir) {
            print!("{w}");
        }
        return Ok(code);
    }

    if cfg.prepare_only {
        println!("\nAssets ready. Signed install base: {}", install_base_path.display());
        return Ok(ExitCode::SUCCESS);
    }

    // --- Interrupt test: kill updater mid-update, then verify recovery ----
    if cfg.interrupt_test {
        let partial_mar_for_recovery = if cfg.complete_update || cfg.tc_partial {
            let (url, filename) = if cfg.nightly {
                (
                    mozilla::nightly_partial_mar_url(&cfg.from, &cfg.to, tnv.unwrap(), &cfg.platform),
                    format!("firefox-nightly-{}-{}.partial.mar", cfg.from, cfg.to),
                )
            } else {
                (
                    mozilla::partial_mar_url(&cfg.from, &cfg.to, &cfg.platform, cfg.candidates),
                    format!("firefox-{}-{}.partial.mar", cfg.from, to_key),
                )
            };
            let path = downloads.join(filename);
            println!("Partial MAR (for interrupt recovery test 2/3):");
            println!("  {url}");
            mozilla::download(&agent, &url, &path)?;
            path
        } else {
            mar_file.clone()
        };
        let complete_mar_for_recovery = to_complete_mar.clone();

        let update_kind = if cfg.complete_update { "complete" } else { "partial" };
        println!("\n== Interrupt test: kill updater during {update_kind} update, then verify recovery ==");
        println!("Validates the .moz-draft safety net (bug 2060275).\n");

        println!("--- Interrupting updater mid-{update_kind}-update ---");
        let interrupt_dir = work.join(tagged(&cfg, "interrupt"));
        let interrupt = updater::interrupt_update(
            &install_base_path,
            &mar_file,
            &interrupt_dir,
            cfg.custom_updater.as_deref(),
            cfg.callback.then_some(cfg.callback_profile),
        )?;

        if interrupt.updater_finished {
            println!("  WARNING: updater finished before it could be killed (exit={})", interrupt.exit);
            println!("  The tree may be cleanly updated; tests below may pass trivially.");
        } else {
            println!("  Updater killed mid-update.");
        }
        println!("  update.status: {}", interrupt.status);
        println!("  Last log line: {}", interrupt.last_log_line);
        if !interrupt.drafts.is_empty() {
            println!("  .moz-draft files ({}):", interrupt.drafts.len());
            for d in &interrupt.drafts {
                println!("    {d}");
            }
        }
        if !interrupt.backups.is_empty() {
            println!("  .moz-backup files ({}):", interrupt.backups.len());
            for b in &interrupt.backups {
                println!("    {b}");
            }
        }
        if interrupt.tobedeleted {
            println!("  tobedeleted\\ directory present");
        }
        if interrupt.drafts.is_empty() && interrupt.backups.is_empty() && !interrupt.updater_finished {
            println!("  No .moz-draft or .moz-backup files found.");
        }

        let install_dir = interrupt_dir.join("install");
        let report = from_manifest.classify(&to_manifest, &install_dir, true, classify_ignore)?;
        if report.is_clean_rolledback() {
            println!("  Tree: all files at FROM version (originals intact)");
        } else if report.is_clean_updated() {
            println!("  Tree: all files at TO version (update completed before kill)");
        } else {
            println!("  Tree: DAMAGED (mixed versions)");
            for f in &report.stale {
                println!("    STALE(from) : {f}");
            }
            for f in &report.corrupt {
                println!("    CORRUPT     : {f}");
            }
            for f in &report.destroyed {
                println!("    DESTROYED   : {f}");
            }
        }

        if interrupt.drafts.is_empty() {
            println!("\n  No .moz-draft files found after interrupt.");
            if report.is_clean_updated() {
                println!("  The updater completed before it could be meaningfully interrupted.");
            } else {
                println!("  This updater may not have the .moz-draft fix (bug 2060275),");
                println!("  or the DRAFT phase was too fast to catch.");
            }
            println!("  Cannot validate the .moz-draft safety net without .moz-draft files.");
            return Ok(ExitCode::FAILURE);
        }

        let mut results = [""; 3];
        let mut fail_count = 0u32;

        // Test 1: Firefox startup from interrupted tree
        println!("\n--- Test 1/3: Firefox startup from interrupted tree ---");
        let test1_dir = work.join(tagged(&cfg, "interrupt-test1"));
        let _ = std::fs::remove_dir_all(&test1_dir);
        std::fs::create_dir_all(&test1_dir)
            .map_err(|e| format!("create test1 dir: {e}"))?;
        let test1_install = test1_dir.join("install");
        updater::copy_tree(&install_dir, &test1_install)?;
        let profile1 = test1_dir.join("ffprofile");
        println!("  Launching firefox.exe --headless ...");
        match updater::verify_startup(&test1_install, &profile1)? {
            updater::StartupCheck::StillRunning => {
                println!("  PASS: Firefox started normally (stayed running for 30s)");
                results[0] = "PASS";
            }
            updater::StartupCheck::Exited(0) => {
                println!("  PASS: Firefox started and exited cleanly (code 0)");
                results[0] = "PASS";
            }
            updater::StartupCheck::Exited(code) => {
                println!(
                    "  FAIL: Firefox exited with code {code} (0x{:08X})",
                    code as u32
                );
                results[0] = "FAIL";
                fail_count += 1;
            }
            updater::StartupCheck::NoStart(code, text) => {
                println!("  FAIL: NO-START (message box: {text}), exit code {code}");
                results[0] = "FAIL";
                fail_count += 1;
            }
            updater::StartupCheck::NoExe => {
                println!("  FAIL: firefox.exe is missing from the tree");
                results[0] = "FAIL";
                fail_count += 1;
            }
            updater::StartupCheck::SpawnFailed(e) => {
                println!("  FAIL: firefox.exe could not be started: {e}");
                results[0] = "FAIL";
                fail_count += 1;
            }
            updater::StartupCheck::Troubleshoot(t) => {
                // SR-O15: the profile's startup-crash count, not the tree.
                println!("  INCONCLUSIVE (counted as a failure): TROUBLESHOOT ({t})");
                results[0] = "FAIL";
                fail_count += 1;
            }
        }

        // Test 2: Partial update recovery
        println!("\n--- Test 2/3: Non-staged partial update on interrupted tree ---");
        let test2_dir = work.join(tagged(&cfg, "interrupt-test2"));
        let _ = std::fs::remove_dir_all(&test2_dir);
        std::fs::create_dir_all(&test2_dir)
            .map_err(|e| format!("create test2 dir: {e}"))?;
        let test2_install = test2_dir.join("install");
        updater::copy_tree(&install_dir, &test2_install)?;
        let patch2 = test2_dir.join("patch");
        println!("  Staging partial MAR and running updater to completion ...");
        let apply2 = updater::apply_update(
            &test2_install,
            &partial_mar_for_recovery,
            &patch2,
            cfg.custom_updater.as_deref(),
        )?;
        println!("  Updater exit={}, status={}", apply2.exit, apply2.status);
        let report2 = from_manifest.classify(&to_manifest, &test2_install, true, classify_ignore)?;
        let drafts2 = updater::find_drafts(&test2_install)?;
        let backups2 = updater::find_backups(&test2_install)?;
        if report2.is_clean_updated() {
            println!("  PASS: Tree cleanly updated to TO version");
            results[1] = "PASS";
        } else {
            println!("  FAIL: Tree not cleanly updated after partial update");
            println!(
                "    {} at target, {} stale, {} corrupt, {} unchanged, {} destroyed",
                report2.updated.len(),
                report2.stale.len(),
                report2.corrupt.len(),
                report2.unchanged.len(),
                report2.destroyed.len()
            );
            for f in &report2.stale {
                println!("    STALE(from) : {f}");
            }
            for f in &report2.corrupt {
                println!("    CORRUPT     : {f}");
            }
            for f in &report2.destroyed {
                println!("    DESTROYED   : {f}");
            }
            results[1] = "FAIL";
            fail_count += 1;
        }
        if !drafts2.is_empty() {
            println!("  Residual .moz-draft files: {}", drafts2.len());
            for d in &drafts2 {
                println!("    {d}");
            }
        }
        if !backups2.is_empty() {
            println!("  Residual .moz-backup files: {}", backups2.len());
        }

        // Test 3: Complete update recovery
        println!("\n--- Test 3/3: Non-staged complete update on interrupted tree ---");
        let test3_dir = work.join(tagged(&cfg, "interrupt-test3"));
        let _ = std::fs::remove_dir_all(&test3_dir);
        std::fs::create_dir_all(&test3_dir)
            .map_err(|e| format!("create test3 dir: {e}"))?;
        let test3_install = test3_dir.join("install");
        updater::copy_tree(&install_dir, &test3_install)?;
        let patch3 = test3_dir.join("patch");
        println!("  Staging complete MAR and running updater to completion ...");
        let apply3 = updater::apply_update(
            &test3_install,
            &complete_mar_for_recovery,
            &patch3,
            cfg.custom_updater.as_deref(),
        )?;
        println!("  Updater exit={}, status={}", apply3.exit, apply3.status);
        let report3 = from_manifest.classify(&to_manifest, &test3_install, true, classify_ignore)?;
        let drafts3 = updater::find_drafts(&test3_install)?;
        let backups3 = updater::find_backups(&test3_install)?;
        if report3.is_clean_updated() {
            println!("  PASS: Tree cleanly updated to TO version");
            results[2] = "PASS";
        } else {
            println!("  FAIL: Tree not cleanly updated after complete update");
            println!(
                "    {} at target, {} stale, {} corrupt, {} unchanged, {} destroyed",
                report3.updated.len(),
                report3.stale.len(),
                report3.corrupt.len(),
                report3.unchanged.len(),
                report3.destroyed.len()
            );
            for f in &report3.stale {
                println!("    STALE(from) : {f}");
            }
            for f in &report3.corrupt {
                println!("    CORRUPT     : {f}");
            }
            for f in &report3.destroyed {
                println!("    DESTROYED   : {f}");
            }
            results[2] = "FAIL";
            fail_count += 1;
        }
        if !drafts3.is_empty() {
            println!("  Residual .moz-draft files: {}", drafts3.len());
            for d in &drafts3 {
                println!("    {d}");
            }
        }
        if !backups3.is_empty() {
            println!("  Residual .moz-backup files: {}", backups3.len());
        }

        let env_now = probe_env();
        for d in [&interrupt_dir, &test1_dir, &test2_dir, &test3_dir] {
            if let Some(w) = env_now.write_into(d) {
                print!("{w}");
            }
        }

        println!("\n== Interrupt test summary ==");
        println!("  Test 1 (Firefox startup):  {}", results[0]);
        println!("  Test 2 (Partial update):   {}", results[1]);
        println!("  Test 3 (Complete update):  {}", results[2]);
        if fail_count == 0 {
            println!("\nAll 3 tests passed.");
        }

        return Ok(if fail_count == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    // --- Read and optionally rewrite the MAR manifest ---------------------
    // H1: --manifest-file replaces it first; --apply-*, --force-fail-* and the
    // after-`type` insertions (--manifest-variant, then
    // --manifest-insert-after-type) then edit it.
    let mut manifest = match &cfg.manifest_file {
        Some(p) => {
            println!("\n== --manifest-file {} replaces updatev3.manifest ==", p.display());
            let text = std::fs::read_to_string(p).map_err(|e| format!("--manifest-file {}: {e}", p.display()))?;
            let mut text = text.replace("\r\n", "\n");
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text
        }
        None => mar::read_manifest(&mar_file)?,
    };

    let (apply_first, apply_last) = cfg
        .manifest_variant
        .and_then(ManifestVariant::reorder)
        .unwrap_or_else(|| (cfg.apply_first.clone(), cfg.apply_last.clone()));
    let has_reorder = !apply_first.is_empty() || !apply_last.is_empty();
    let has_force_fail = cfg.force_fail_before.is_some() || cfg.force_fail_after.is_some();

    if has_reorder {
        println!("\n== Reordering updatev3.manifest ==");
        manifest = reorder_manifest(&manifest, &apply_first, &apply_last);
    }

    // J1: MX's in-place edits (before --force-fail-*, so --force-fail-after
    // firefox.exe lands after the pair).
    let mut entry_edits = EntryEdits::default();
    if let Some(v) = cfg.manifest_variant.filter(|v| v.is_mx()) {
        println!("\n== --manifest-variant {}: firefox.exe through the P/A slot pair ==", v.label());
        let (m, e) = mx_edit(v, &manifest, &mar_file, &to_base)?;
        manifest = m;
        entry_edits = e;
    }

    let mut extra_entries: Vec<(&str, &[u8])> = entry_edits.extra_refs();
    let replace_entries: Vec<(&str, &[u8])> = entry_edits.replace_refs();
    if let Some(ref target) = cfg.force_fail_before {
        println!("\n== Inserting force-fail before '{target}' ==");
        manifest = insert_force_fail(&manifest, target, false)?;
        extra_entries.push(("WILLFAIL.patch", b"NOT-A-VALID-PATCH"));
    } else if let Some(ref target) = cfg.force_fail_after {
        println!("\n== Inserting force-fail after '{target}' ==");
        manifest = insert_force_fail(&manifest, target, true)?;
        extra_entries.push(("WILLFAIL.patch", b"NOT-A-VALID-PATCH"));
    }

    let mut inserts: Vec<String> = cfg.manifest_variant.map_or_else(Vec::new, |v| v.lines(&manifest));
    inserts.extend(cfg.manifest_insert.iter().cloned());
    if !inserts.is_empty() {
        println!(
            "\n== Inserting {} line(s) after `type`{} ==",
            inserts.len(),
            cfg.manifest_variant.map_or(String::new(), |v| format!(" (--manifest-variant {})", v.label()))
        );
        manifest = insert_after_type(&manifest, &inserts)?;
    }
    let has_manifest_edit = cfg.manifest_file.is_some() || !inserts.is_empty();

    println!("\n== updatev3.manifest ==");
    println!("{manifest}");

    // --- --hold: FILE must be a target of the (possibly rewritten) manifest ---
    if let Some(ref file) = cfg.hold {
        let idx = |f: &str| manifest_index(&manifest, f);
        let hold_idx = idx(file).ok_or_else(|| {
            format!("--hold {file}: not a target in updatev3.manifest (see the listing above)")
        })?;
        let show = |i: Option<usize>| i.map_or("absent".to_string(), |i| format!("#{i}"));
        println!(
            "--hold {file}: manifest instruction #{hold_idx} (xul.dll {}, firefox.exe {}; 1-based, excl. `type`)",
            show(idx("xul.dll")),
            show(idx("firefox.exe"))
        );
    }

    // --- --pause-at: validate the trigger against the manifests -----------
    if let Some(ref at) = cfg.pause_at {
        let idx = |f: &str| manifest_index(&manifest, f);
        match at {
            updater::PauseAt::NewBinaries => {
                let mut bin_idx = Vec::new();
                for f in updater::NEW_BINARIES {
                    let size = |m: &manifest::Manifest| m.files.get(f).map(|h| h.size);
                    let (fs, ts) = (size(&from_manifest), size(&to_manifest));
                    if fs.is_none() || ts.is_none() || fs == ts {
                        return Err(format!(
                            "--pause-at new-binaries: {f} FROM size {fs:?} vs TO size {ts:?}; \
                             the sizes must differ for the size trigger to work"
                        ));
                    }
                    let i = idx(f).ok_or_else(|| {
                        format!("--pause-at new-binaries: {f} is not a target in updatev3.manifest")
                    })?;
                    bin_idx.push(i);
                }
                // C2 step 3: the held file must fail *after* both binaries are
                // committed, or the update rolls back before the stray can stamp N+1.
                if let Some(ref file) = cfg.hold {
                    let h = idx(file).unwrap_or(0);
                    if bin_idx.iter().any(|&b| h <= b) {
                        return Err(format!(
                            "--hold {file} (#{h}) must come after both firefox.exe (#{}) and xul.dll (#{}) \
                             in updatev3.manifest with --pause-at new-binaries, otherwise the update fails \
                             before the stray can stamp the --to version",
                            bin_idx[0], bin_idx[1]
                        ));
                    }
                }
                println!(
                    "--pause-at new-binaries: firefox.exe #{}, xul.dll #{} (1-based, excl. `type`)",
                    bin_idx[0], bin_idx[1]
                );
            }
            updater::PauseAt::File(f) => {
                let i = idx(f).ok_or_else(|| {
                    format!("--pause-at {f}: not a target in updatev3.manifest (see the listing above)")
                })?;
                println!("--pause-at {f}: manifest instruction #{i} (1-based, excl. `type`)");
            }
            // C4: pause inside FILE's EXECUTE commit. With --hold-draft the commit
            // then fails, so FILE must come after both binaries, or the update rolls
            // back before the stray can stamp the --to version.
            updater::PauseAt::Commit(f) => {
                let i = idx(f).ok_or_else(|| {
                    format!("--pause-at commit:{f}: not a target in updatev3.manifest (see the listing above)")
                })?;
                // With --no-stray (H4-run: a pure EXECUTE failure) no stray stamps, so
                // any FILE is fine, e.g. commit:xul.dll = an EXECUTE failure before firefox.exe.
                // H6-run (M19): on a re-written MAR (--manifest-variant, --apply-*)
                // a pause before a new binary's commit is the point of the test (the
                // stray must *not* find a --to firefox.exe): a note, not an error.
                let rewritten =
                    cfg.manifest_variant.is_some() || !cfg.apply_first.is_empty() || !cfg.apply_last.is_empty();
                if cfg.hold_draft && !cfg.no_stray {
                    for b in updater::NEW_BINARIES {
                        if let Some(bi) = idx(b) {
                            if i <= bi && rewritten {
                                println!(
                                    "--pause-at commit:{f} (#{i}) with --hold-draft comes before {b} (#{bi}) in the \
                                     re-written manifest: the stray runs before {b}'s commit, which never happens"
                                );
                            } else if i <= bi {
                                return Err(format!(
                                    "--pause-at commit:{f} (#{i}) with --hold-draft must come after {b} (#{bi}) in updatev3.manifest"
                                ));
                            }
                        }
                    }
                }
                println!(
                    "--pause-at commit:{f}: manifest instruction #{i} (xul.dll {:?}, firefox.exe {:?}; 1-based, excl. `type`){}",
                    idx("xul.dll"), idx("firefox.exe"),
                    if cfg.hold_draft { "; --hold-draft: the commit will fail" } else { "" }
                );
            }
        }
    }
    // --- --stale-backup / --block-draft: validate and build the planted content ---
    let stale_backups = build_stale_backups(cfg, &manifest, &root, &install_base_path, &from_manifest, &to_manifest)?;
    // With --chain, --block-draft / --corrupt-source belong to step 2 (validated
    // against step 2's MAR by prepare_chain), not to this update.
    let step1_block_draft = if cfg.chain.is_some() { None } else { cfg.block_draft.as_ref() };
    if let Some(f) = step1_block_draft {
        let ops = manifest_ops(&manifest, f);
        if !ops.iter().any(|op| matches!(*op, "patch" | "patch-if" | "add" | "add-if" | "add-if-not")) {
            return Err(format!(
                "--block-draft {f}: must be a patch/add target in updatev3.manifest (found: {})",
                if ops.is_empty() { "not a target".to_string() } else { ops.join(", ") }
            ));
        }
        if matches!(&cfg.pause_at, Some(updater::PauseAt::Commit(c)) if c == f) {
            return Err(format!("--block-draft {f} cannot be combined with --pause-at commit:{f} (both use {f}.moz-draft)"));
        }
        println!(
            "--block-draft {f}: manifest instruction #{} ({}); post-fix (156+) updaters only",
            manifest_index(&manifest, f).unwrap_or(0),
            ops.join(", ")
        );
    }
    let corrupt_sources = if cfg.chain.is_some() {
        Vec::new()
    } else {
        build_corrupt_sources(cfg, &manifest, &install_base_path, &from_manifest, &to_manifest)?
    };
    // --- --fill-to (I1): the space budget, checked against the volume now
    // (estimate: free space minus the FROM tree), again after staging ---
    let fill = match &cfg.fill_to {
        None => None,
        Some(f) => {
            let planted: Vec<String> = cfg.stale_backups.iter().map(|(f, _)| format!("{f}.moz-backup")).collect();
            let mut spec = fill_spec(f, &manifest, &mar_file, &from_manifest, &to_manifest, cfg.callback, &planted)?;
            spec.slack = cfg.fill_slack;
            let dir = updater::install_root().ok_or("--fill-to requires --install-root")?;
            let (free, cluster, volume) = updater::volume_space(dir)?;
            let staging: u64 = from_manifest.files.values().map(|h| updater::round_up(h.size, cluster)).sum();
            let note = format!(
                "on {volume} ({} free now - {} for the FROM tree), free space after staging is about",
                updater::mb(free),
                updater::mb(staging)
            );
            let filler = spec.filler_for(free.saturating_sub(staging), cluster, &note)?;
            println!(
                "--fill-to {f}: manifest instruction #{}; estimated filler {} ({})",
                manifest_index(&manifest, f).unwrap_or(0),
                updater::mb(filler),
                spec.breakdown(cluster)
            );
            Some(spec)
        }
    };
    let injections = updater::Injections {
        stale_backups: &stale_backups,
        block_draft: step1_block_draft.map(String::as_str),
        corrupt_sources: &corrupt_sources,
        fill: fill.as_ref(),
    };
    let injected_hashes = injections.injected_hashes();

    // --- --kill-at-discard: resolve FILE and predict the leftover backups ---
    let kill_spec = match &cfg.kill_at_discard {
        None => None,
        Some(label) => {
            // The FROM precomplete pass runs for `type "complete"` only (not
            // MXC's `type "partial"`), from the staged FROM tree (J1:
            // --from-precomplete-no-exe edits it).
            let precomplete = if manifest_is_complete(&manifest) {
                Some(std::fs::read_to_string(run_base.join("precomplete")).map_err(|e| {
                    format!("--kill-at-discard: read the FROM precomplete (complete updates remove its files first): {e}")
                })?)
            } else {
                None
            };
            let planted: Vec<String> = cfg.stale_backups.iter().map(|(f, _)| format!("{f}.moz-backup")).collect();
            let k = resolve_kill_at_discard("--kill-at-discard", label, &manifest, precomplete.as_deref(), &from_manifest, &planted)?;
            if cfg.stale_backups.iter().any(|(f, _)| *f == k.file) {
                return Err(format!(
                    "--kill-at-discard {label} cannot be combined with --stale-backup {0} (both use {0}.moz-backup)",
                    k.file
                ));
            }
            Some(k)
        }
    };

    let pause_spec = cfg.pause_at.clone().map(|at| updater::PauseSpec {
        at,
        stray_exit: cfg.stray_exit.unwrap_or(updater::StrayExit::Keep),
        hold_draft: cfg.hold_draft,
        probe_open: cfg.probe_open.clone(),
        hold_at_trigger: cfg.hold_at_trigger.clone(),
        no_stray: cfg.no_stray,
        stray_visible: cfg.stray_visible,
    });
    // --pause-at, --kill-at-discard, --staged, --stray-before and
    // --expect-signature-failure imply --delays 0.
    let delays: Vec<u64> = if pause_spec.is_some()
        || kill_spec.is_some()
        || cfg.staged
        || cfg.stray_before
        || cfg.expect_signature_failure
    {
        vec![0]
    } else {
        cfg.delays_ms.clone()
    };

    let mar_rewritten = has_reorder || has_force_fail || has_manifest_edit;
    let genuine_mar = mar_file.clone();
    let mar_file = if has_manifest_edit {
        // H1: under work/mars/ (downloads/ is the operator's cache), named by
        // the variant and the manifest's hash so each edit gets its own MAR.
        let dir = work.join("mars");
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let hash = manifest::bytes_to_hex(&manifest::hash_bytes(manifest.as_bytes()).sha256);
        let tag = cfg.manifest_variant.map_or("edited", |v| v.label());
        let modified_mar = dir.join(format!(
            "{}-{tag}{}{}-{}.mar",
            mar_file.file_stem().unwrap().to_string_lossy(),
            if has_reorder { "-reordered" } else { "" },
            if has_force_fail { "-forcefail" } else { "" },
            &hash[..12]
        ));
        mar::rewrite_mar_manifest(&mar_file, &modified_mar, &manifest, &extra_entries, &replace_entries)?;
        println!("Modified MAR: {}", modified_mar.display());
        modified_mar
    } else if has_reorder || has_force_fail {
        let mut suffix = String::new();
        if has_reorder { suffix.push_str("-reordered"); }
        if has_force_fail { suffix.push_str("-forcefail"); }
        let modified_mar = downloads.join(
            mar_file
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned()
                + &suffix
                + ".mar",
        );
        mar::rewrite_mar_manifest(&mar_file, &modified_mar, &manifest, &extra_entries, &[])?;
        println!("Modified MAR: {}", modified_mar.display());
        modified_mar
    } else {
        mar_file
    };

    // --- --chain: steps 2 (and 3)'s MARs, references and failure triggers ---
    let chain_ctx = match &cfg.chain {
        None => None,
        Some(mode) => {
            // A next-version partial TO -> TO2 and its reference tree.
            let prep_next = |to2: &str, flag: &str| -> Result<(PathBuf, ChainNext), String> {
                let url = mozilla::partial_mar_url(&cfg.to, to2, &cfg.platform, None);
                let partial = downloads.join(format!("firefox-{}-{to2}.partial.mar", cfg.to));
                println!("
{flag}: partial MAR ({} -> {to2}):
  {url}", cfg.to);
                mozilla::download(&agent, &url, &partial)?;
                let url = mozilla::complete_mar_url(to2, &cfg.platform, None);
                let complete = downloads.join(format!("firefox-{to2}.complete.mar"));
                println!("{flag}: complete MAR (signed {to2}, third reference tree):
  {url}");
                mozilla::download(&agent, &url, &complete)?;
                let base = install_base_root.join(format!("firefox-{to2}"));
                mar::build_signed_base(&complete, &base, channel_id)?;
                let (version, build_id) = mar::app_version(&base)?;
                println!("  {flag} base {}: Version={version} BuildID={build_id}", base.display());
                if version != app_ver(to2) {
                    return Err(format!(
                        "{flag} base {} is Version={version}, expected {}; delete it to force re-extraction",
                        base.display(),
                        app_ver(to2)
                    ));
                }
                // SR-O24: TO2 is installed (and its callback launched) by step 2 / 3.
                crash_report::check_trees(&[(&format!("{flag} TO2"), &version)])?;
                let manifest = manifest::Manifest::load_or_build(
                    &base,
                    &install_base_root.join(format!("firefox-{to2}.manifest.tsv")),
                )?;
                let expected = profile::ExpectedStamps::from_trees(&to_base, &base)?;
                Ok((partial, ChainNext { manifest, label: to2.to_string(), expected }))
            };
            let (mar, next) = match mode {
                // --chain-manifest-variant edits the genuine MAR, not step 1's.
                // O24: --chain-manifest-variant genuine applies it as is.
                ChainMode::Same if cfg.chain_manifest_variant.is_some() || cfg.chain_genuine => (genuine_mar.clone(), None),
                ChainMode::Same => (mar_file.clone(), None),
                ChainMode::Complete => (to_complete_mar.clone(), None),
                ChainMode::Next(to2) => {
                    let (partial, n) = prep_next(to2, "--chain-mar")?;
                    (partial, Some(n))
                }
            };
            // H3-run (M9): step 2's MAR with a --manifest-variant edit.
            let (mar, manifest_text) = match cfg.chain_manifest_variant {
                None => (mar, None),
                Some(v) => {
                    let mut m = mar::read_manifest(&mar)?;
                    if let Some((first, last)) = v.reorder() {
                        m = reorder_manifest(&m, &first, &last);
                    }
                    // J1: MX/MXC's pair and entries (TO's firefox.exe: step 2 goes to TO).
                    let mut edits = EntryEdits::default();
                    if v.is_mx() {
                        let (em, e) = mx_edit(v, &m, &mar, &to_base)?;
                        m = em;
                        edits = e;
                    }
                    let lines = v.lines(&m);
                    m = insert_after_type(&m, &lines)?;
                    let dir = work.join("mars");
                    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
                    let hash = manifest::bytes_to_hex(&manifest::hash_bytes(m.as_bytes()).sha256);
                    let out = dir.join(format!(
                        "{}-{}{}-{}.mar",
                        mar.file_stem().unwrap().to_string_lossy(),
                        v.label(),
                        if v.reorder().is_some() { "-reordered" } else { "" },
                        &hash[..12]
                    ));
                    mar::rewrite_mar_manifest(&mar, &out, &m, &edits.extra_refs(), &edits.replace_refs())?;
                    println!("\n== --chain-manifest-variant {}: step 2's updatev3.manifest ==\n{m}", v.label());
                    println!("Step 2's modified MAR: {}", out.display());
                    (out, Some(m))
                }
            };
            let mut step2_label = if cfg.chain_genuine { format!("{}-genuine", mode.label()) } else { mode.label().to_string() };
            // O28: step 2 killed in Finish(OK), predicted on the TO tree plus
            // step 1's predicted leftovers (the `-if` tests of a variant).
            let step2_kill = match &cfg.chain_kill_at_discard {
                None => None,
                Some(label) => {
                    let m = mar::read_manifest(&mar)?;
                    let pre = if manifest_is_complete(&m) {
                        Some(std::fs::read_to_string(to_base.join("precomplete")).map_err(|e| {
                            format!("--chain-kill-at-discard: read the TO precomplete (step 2 is a complete update): {e}")
                        })?)
                    } else {
                        None
                    };
                    let planted = kill_spec.as_ref().map_or_else(Vec::new, |k| k.predicted.clone());
                    step2_label.push_str("-killed");
                    let mut k = resolve_kill_at_discard("--chain-kill-at-discard (step 2)", label, &m, pre.as_deref(), &to_manifest, &planted)?;
                    // Step 1's leftovers that no step-2 action backs up
                    // (e.g. MX's L under a genuine step 2) are left too.
                    let actions = backup_creating_actions(&m, pre.as_deref(), &to_manifest, &planted);
                    let norm = |s: &str| s.replace('\\', "/").to_ascii_lowercase();
                    for p in &planted {
                        let target = p.strip_suffix(".moz-backup").unwrap_or(p);
                        if !actions.iter().any(|t| norm(t) == norm(target)) {
                            k.predicted.push(p.clone());
                        }
                    }
                    k.predicted.sort();
                    k.predicted.dedup();
                    println!("--chain-kill-at-discard (step 2): with step 1's untouched leftovers, predicted {}", k.predicted.len());
                    Some(k)
                }
            };
            let mut steps = vec![ChainStep {
                label: step2_label.clone(),
                mar,
                next,
                staged: cfg.staged,
                block_draft: None,
                corrupt_sources: Vec::new(),
                custom_updater: cfg.chain_custom_updater.clone(),
                manifest_text,
                kill: step2_kill,
            }];
            if let Some(to2) = &cfg.chain_next {
                // O28: `--chain-next same` re-applies step 1's MAR (judged
                // against (FROM, TO)), with --chain-next-custom-updater.
                let (mar, next) = if cfg.chain_next_same() {
                    (mar_file.clone(), None)
                } else {
                    let (partial, n) = prep_next(to2, "--chain-next")?;
                    (partial, Some(n))
                };
                steps.push(ChainStep {
                    label: to2.clone(),
                    mar,
                    next,
                    staged: false,
                    block_draft: None,
                    corrupt_sources: Vec::new(),
                    custom_updater: cfg.chain_next_custom_updater.clone(),
                    manifest_text: None,
                    kill: None,
                });
            }
            // The failure triggers belong to the last step.
            let n_steps = steps.len() + 1;
            let last = steps.last_mut().expect("step 2");
            last.block_draft = cfg.block_draft.clone();
            last.corrupt_sources = cfg.corrupt_sources.clone();
            let m2 = mar::read_manifest(&last.mar)?;
            if let Some(ref f) = cfg.block_draft {
                let ops = manifest_ops(&m2, f);
                if !ops.iter().any(|op| matches!(*op, "patch" | "patch-if" | "add" | "add-if" | "add-if-not")) {
                    return Err(format!(
                        "--block-draft {f} (step {n_steps}): must be a patch/add target in the step-{n_steps} updatev3.manifest (found: {})",
                        if ops.is_empty() { "not a target".to_string() } else { ops.join(", ") }
                    ));
                }
            }
            for f in &cfg.corrupt_sources {
                let ops = manifest_ops(&m2, f);
                if !ops.iter().any(|op| matches!(*op, "patch" | "patch-if")) {
                    return Err(format!(
                        "--corrupt-source {f} (step {n_steps}): must be a patch target in the step-{n_steps} updatev3.manifest (found: {})",
                        if ops.is_empty() { "not a target".to_string() } else { ops.join(", ") }
                    ));
                }
            }
            for (i, st) in steps.iter().enumerate() {
                println!(
                    "--chain: step {} = {} with {}{}{}{}{}{}",
                    i + 2,
                    st.mar.display(),
                    st.custom_updater.as_ref().map_or("the installed updater.exe".to_string(), |p| format!("{} (as updater-custom.exe)", p.display())),
                    if st.staged { ", staged" } else { "" },
                    st.kill.as_ref().map_or(String::new(), |k| format!(", killed at the discard of {}.moz-backup", k.file)),
                    st.block_draft.as_ref().map_or(String::new(), |f| format!(", --block-draft {f}")),
                    if st.corrupt_sources.is_empty() { String::new() } else { format!(", --corrupt-source {}", st.corrupt_sources.join(",")) },
                    st.next.as_ref().map_or(String::new(), |n| format!("; judged against ({to_label}, {})", n.label)),
                );
            }
            let mut label = step2_label;
            if cfg.staged {
                label.push_str("-staged");
            }
            if let Some(to2) = &cfg.chain_next {
                label.push_str(&format!("-then-{to2}"));
            }
            Some(ChainCtx { label, steps })
        }
    };

    // --- Lock test: hold files open directly, no Firefox -----------------
    if cfg.lock_test {
        println!("\n== Lock test: holding dependentlibs.list + DLLs open during update ==");
        let lock_name = tagged(&cfg, "lock-test");
        let run_dir = work.join(&lock_name);
        let outcome = updater::lock_during_update(
            &run_base,
            &from_manifest,
            &to_manifest,
            &mar_file,
            &run_dir,
            cfg.simulate_removefile,
            cfg.windbgx,
            run_custom,
            has_force_fail,
            &expected,
        )?;
        let buf = report(&lock_name, &outcome, false);
        let state_suffix = match outcome.tree_state {
            TreeState::Damaged => "DAMAGED",
            TreeState::RollbackOk => "ROLLBACK",
            TreeState::Updated => "UPDATED",
            TreeState::UpdatedDirty => "UPDATED-DIRTY",
        };
        let snapshot = updater::free_snapshot_path(&work.join(format!("{lock_name}-{state_suffix}")));
        if let Err(e) = updater::rename_retry(&run_dir, &snapshot) {
            println!("  warning: could not rename to snapshot: {e}");
        }
        let env_dir = if snapshot.exists() { &snapshot } else { &run_dir };
        if let Some(w) = probe_env().write_into(env_dir) {
            print!("{w}");
        }
        if outcome.tree_state == TreeState::Damaged {
            let install_in_snapshot = snapshot.join("install");
            let summary_report = from_manifest
                .classify(&to_manifest, &install_in_snapshot, true, classify_ignore)
                .unwrap_or(outcome.report.clone());
            let _ = summary_report.write_summary(&install_in_snapshot.join("file-status.txt"), &from_label, &to_label);
        }
        print!("{buf}");
        return Ok(if outcome.tree_state == TreeState::Damaged {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    // --- 3. Sweep launch-during-update -----------------------------------
    // Clean up stale Firefox startup registrations (Run keys + scheduled
    // tasks) left by previous runs or manual launches from DAMAGED trees.
    updater::cleanup_firefox_registrations(&root);

    // Deliberately serial: overlapping attempts contend for CPU/disk, shift the
    // updater's backup phase off the race window, and suppress the reproduction.
    let total = delays.len() as u32 * cfg.iterations;
    println!(
        "\n== Launch-during-update sweep ({} delays x {} iterations) ==",
        delays.len(),
        cfg.iterations
    );

    // --- SR-D1: --seed-session in the sweep: FROM seeds ffprofile/ in every
    // attempt, on its staged install\ before the updater (updater::SeedHook).
    // SR-E1: --seed-from copies an earlier run's profile instead.
    let seed_spec = if cfg.session_seq.is_none() { seed_source(cfg) } else { None };
    let seed_slot: std::cell::RefCell<Option<session_sweep::SweepSeed>> = std::cell::RefCell::new(None);
    let seed_fn = |install: &Path, prof: &Path| -> Result<(), String> {
        let spec = seed_spec.as_ref().expect("--seed-session or --seed-from");
        let mut seed = session_sweep::seed_attempt(install, prof, spec, &from_label)?;
        seed.at_from = Some(match from_manifest.classify(&to_manifest, install, false, classify_ignore) {
            Ok(r) => (
                r.is_clean_rolledback() && r.stale.len() + r.unchanged.len() == from_manifest.files.len(),
                format!(
                    "{} at FROM, {} identical in both, {} at TO, {} matching neither, {} missing",
                    r.stale.len(),
                    r.unchanged.len(),
                    r.updated.len(),
                    r.corrupt.len(),
                    r.destroyed.len()
                ),
            ),
            Err(e) => (false, format!("classify failed: {e}")),
        });
        *seed_slot.borrow_mut() = Some(seed);
        Ok(())
    };
    let seed_hook: Option<updater::SeedHook> = if seed_spec.is_some() { Some(&seed_fn) } else { None };

    let mut damaged_dirs: Vec<PathBuf> = Vec::new();
    let mut tally: Vec<(&'static str, profile::ProfileVerdict)> = Vec::new();
    let mut relaunch_tally: Vec<(&'static str, profile::ProfileVerdict, Option<updater::RelaunchVerdict>)> = Vec::new();
    let mut lockout_dirs: Vec<PathBuf> = Vec::new();
    let mut chain_all_ok = true;
    let mut sig_results: Vec<bool> = Vec::new();
    let mut n = 0u32;
    let mut stopped: Option<String> = None;
    'sweep: for &delay in &delays {
        for iter in 1..=cfg.iterations {
            n += 1;
            // O27: stop cleanly instead of recording `failed: 70` attempts.
            if cfg.min_free > 0 {
                match updater::volume_space(&work) {
                    Ok((avail, _, root)) if avail < cfg.min_free => {
                        let msg = format!(
                            "== Sweep stopped before attempt {n}/{total}: {} free on {root} (work\\), below --min-free {} ==\n\
                             {} attempt(s) ran; free space (e.g. old work\\ snapshots, or --trim) and re-run.",
                            updater::mb(avail),
                            updater::mb(cfg.min_free),
                            n - 1
                        );
                        println!("\n{msg}");
                        stopped = Some(msg);
                        break 'sweep;
                    }
                    Ok(_) => {}
                    Err(e) => println!("\n  warning: --min-free: {e}"),
                }
            }
            let (delay_label, run_name) = match (&pause_spec, &kill_spec) {
                (Some(p), _) if !p.launches_stray() => (
                    format!(
                        "pause-at {}{}{}{}{}",
                        p.at.label(),
                        p.probe_open.as_ref().map_or(String::new(), |f| format!(", probe-open {f}")),
                        p.hold_at_trigger.as_ref().map_or(String::new(), |f| format!(", hold-at-trigger {f}")),
                        if cfg.stray_before { ", stray-before" } else { "" },
                        if p.no_stray { ", hold-draft, no stray" } else { "" }
                    ),
                    format!("pause-iter{iter}"),
                ),
                (Some(p), _) => (
                    format!("pause-at {} (stray-exit {})", p.at.label(), p.stray_exit.label()),
                    format!("pause-iter{iter}"),
                ),
                (None, Some(k)) => match &chain_ctx {
                    Some(c) => (
                        format!("kill-at-discard {}, then --chain {}", k.label, c.label),
                        format!("chain-{}-kill-{}-iter{iter}", c.label, k.label.replace('/', "_")),
                    ),
                    None => (
                        format!("kill-at-discard {}", k.label),
                        format!("kill-{}-iter{iter}", k.label.replace('/', "_")),
                    ),
                },
                (None, None) if cfg.staged => ("staged".to_string(), format!("staged-iter{iter}")),
                (None, None) if cfg.stray_before => ("stray-before".to_string(), format!("straybefore-iter{iter}")),
                (None, None) if cfg.expect_signature_failure => {
                    ("expect-signature-failure".to_string(), format!("sigfail-iter{iter}"))
                }
                (None, None) if delay == 0 => ("adaptive".to_string(), format!("adaptive-iter{iter}")),
                (None, None) => (format!("{delay}ms"), format!("t{delay}-iter{iter}")),
            };
            let run_name = tagged(cfg, &run_name);
            let run_dir = work.join(&run_name);
            // SR-O6: held until the snapshot rename (which reaps a kept stray).
            let _update_lock = update_lock::hold(&updater::install_path(&run_dir));
            println!("\n[{n}/{total}] delay={delay_label} iter={iter}");

            let mut outcome = updater::launch_during_update(
                &run_base,
                &from_manifest,
                &to_manifest,
                &mar_file,
                &run_dir,
                delay,
                cfg.callback.then_some(cfg.callback_profile),
                cfg.simulate_removefile,
                cfg.windbgx,
                run_custom,
                has_force_fail,
                cfg.launch_during.as_deref(),
                cfg.hold.as_deref(),
                cfg.no_stray || cfg.expect_signature_failure,
                cfg.stray_before,
                pause_spec.as_ref(),
                kill_spec.as_ref(),
                cfg.staged && cfg.chain.is_none(),
                &injections,
                &expected,
                cfg.scanner.map(|hold_ms| scanner::ScanSpec {
                    hold_ms,
                    share: cfg.scanner_share,
                    retry_ms: cfg.scanner_retry,
                }),
                seed_hook,
            )?;
            // SR-D1: the seeded profile right after the updater (what the
            // stray and the callback wrote), with a copy of its session files.
            let mut sweep_session = seed_slot.borrow_mut().take().map(|s| session_sweep::SweepSession::new(s, &run_dir));
            // SR-D2: the pause stray's session (--stray-exit kill-after-write|close).
            if let Some(st) = outcome.pause.as_ref().and_then(|p| p.stray_session.as_ref()) {
                let path = run_dir.join("stray-session.txt");
                std::fs::write(&path, st.render()).map_err(|e| format!("write {}: {e}", path.display()))?;
                if let Some(ss) = sweep_session.as_mut() {
                    ss.stray_point(st, &run_dir);
                }
            }
            if let (Some(ss), Some(cb)) = (sweep_session.as_mut(), outcome.callback.as_ref()) {
                // SR-O3: the callback on the seeded profile (--callback-profile same).
                ss.callback = Some((cb.verdict_text(), cb.render()));
                // SR-O12: a visible callback is a session launch: its row.
                ss.callback_row = cb.session.as_ref().map(|l| {
                    let (g, o) = l.hit_count();
                    (session_seq::StepVerdict::of(l).label(), format!("{g}/{o}"), l.cache.short().to_string())
                });
            }
            if let Some(ss) = sweep_session.as_mut() {
                ss.point(if chain_ctx.is_some() { "after step 1's updater (--chain)" } else { "after the updater" }, &run_dir);
                session_seq::copy_session_files(&run_dir.join("ffprofile"), &run_dir.join("session-after-updater"))?;
            }
            // --chain: step 1 is recorded under step1/, and from here on
            // `outcome` is step 2's (tree state, profile, relaunch, snapshot name).
            let mut chain_out: Option<ChainOut> = None;
            if let Some(ctx) = &chain_ctx {
                let (step2, c) = run_chain(
                    cfg, ctx, &run_dir, &run_name, outcome, &from_manifest, &to_manifest, &expected,
                    &from_label, &to_label, classify_ignore,
                )?;
                chain_all_ok &= c.end_to_end;
                outcome = step2;
                chain_out = Some(c);
                if let Some(ss) = sweep_session.as_mut() {
                    ss.point("after the chain (TO stamp launch, later steps)", &run_dir);
                }
            }
            let ahead = outcome.profile.verdict == profile::ProfileVerdict::Ahead;
            // Relaunch before the snapshot rename, so the install path still
            // matches the stamp's LastPlatformDir.
            if cfg.relaunch_check && ahead {
                relaunch_check(&run_dir, &mut outcome, cfg.relaunch_visible)?;
                if let Some(ss) = sweep_session.as_mut() {
                    ss.point("after the --relaunch-check relaunch", &run_dir);
                }
            }
            // SR-D1: --session-relaunch, each on its own copy of ffprofile/.
            if let (Some(ss), Some(kinds)) = (sweep_session.as_mut(), &cfg.session_relaunch) {
                ss.relaunch_all(
                    &run_dir,
                    kinds,
                    &updater::install_path(&run_dir),
                    &install_base_path,
                    &to_base,
                    &expected.from,
                    cfg.session_relaunch_purge,
                )?;
            }
            let mut buf = match &chain_out {
                Some(c) => format!("{}{}", c.prefix, report(&format!("{run_name} [{}]", c.last_step.replace("step", "step ")), &outcome, cfg.split_dirty)),
                None => report(&run_name, &outcome, cfg.split_dirty),
            };
            if let Some(ss) = &sweep_session {
                buf.push_str(&ss.report_lines());
            }

            let state_suffix = match outcome.tree_state {
                TreeState::Damaged => "DAMAGED",
                TreeState::RollbackOk => "ROLLBACK",
                TreeState::Updated => "UPDATED",
                TreeState::UpdatedDirty => "UPDATED-DIRTY",
            };
            let tally_state = if cfg.split_dirty && outcome.dirt_only_updater { DIRTY_ONLY_UPDATER } else { state_suffix };
            tally.push((tally_state, outcome.profile.verdict));
            let relaunch_verdict = outcome.relaunch.as_ref().map(|r| r.verdict);
            relaunch_tally.push((tally_state, outcome.profile.verdict, relaunch_verdict));
            let lockout = relaunch_verdict == Some(updater::RelaunchVerdict::Lockout);
            let snapshot = updater::free_snapshot_path(&work.join(format!(
                "{run_name}-{state_suffix}{}{}",
                if ahead { "-AHEAD" } else { "" },
                if lockout { "-LOCKOUT" } else { "" }
            )));
            // --install-root (I1): the tree back into work\<run>\ first.
            if let Some(fi) = &outcome.fill {
                buf.push_str(&format!("  {}", indent(&fi.render(), "  ")));
            }
            let install_note = match updater::bring_install_home(&run_dir) {
                Ok(note) => note,
                Err(e) => Some(format!("  warning: --install-root: could not bring the install back: {e}\n")),
            };
            if let Some(note) = &install_note {
                buf.push_str(note);
            }
            if let Err(e) = updater::rename_retry(&run_dir, &snapshot) {
                buf.push_str(&format!("  warning: could not rename to snapshot: {e}\n"));
            }
            let status_file = if snapshot.exists() { snapshot.join("profile-status.txt") } else { run_dir.join("profile-status.txt") };
            if let Some(note) = &install_note {
                let f = status_file.with_file_name("install-root.txt");
                if let Err(e) = std::fs::write(&f, note.trim_start()) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Some(fi) = &outcome.fill {
                let f = status_file.with_file_name("fill-to.txt");
                let text = format!("{}update.status: {}\n{}", fi.render(), outcome.status, outcome.log_scan.render());
                if let Err(e) = std::fs::write(&f, text) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Err(e) = std::fs::write(&status_file, profile_status_text(&outcome)) {
                buf.push_str(&format!("  warning: could not write {}: {e}\n", status_file.display()));
            }
            if let Some(ss) = &sweep_session {
                let f = status_file.with_file_name("session-status.txt");
                if let Err(e) = std::fs::write(&f, ss.render()) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Some(w) = probe_env().write_into(status_file.parent().unwrap_or(&run_dir)) {
                buf.push_str(&w);
            }
            // --chain: the last step's own records go to step2/ (or step3/;
            // the earlier steps' are in step1/, step2/).
            let step_dir = match &chain_out {
                Some(c) => status_file.with_file_name(c.last_step),
                None => status_file.parent().unwrap_or(&run_dir).to_path_buf(),
            };
            if chain_out.is_some() {
                let f = step_dir.join("profile-status.txt");
                if let Err(e) = std::fs::write(&f, profile_status_text(&outcome)) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Some(inj) = &outcome.injections {
                let f = step_dir.join("stale-backup.txt");
                if let Err(e) = std::fs::write(&f, format!("{}{}", inj.render(), outcome.log_scan.render())) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Some(st) = &outcome.staged {
                let f = status_file.with_file_name("staged.txt");
                let text = format!(
                    "{}final install: tree={state_suffix} status={} exit={}\n",
                    st.render(),
                    outcome.status,
                    outcome.exit
                );
                if let Err(e) = std::fs::write(&f, text) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if let Some(sc) = &outcome.scanner {
                let f = status_file.with_file_name("scanner.txt");
                if let Err(e) = std::fs::write(&f, sc.render(true)) {
                    buf.push_str(&format!("  warning: could not write {}: {e}
", f.display()));
                }
            }
            if let Some(k) = &outcome.kill {
                let f = status_file.with_file_name("kill-at-discard.txt");
                let text = format!("{}update.status: {}\n", k.render(), outcome.status);
                if let Err(e) = std::fs::write(&f, text) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            // H1: the manifest this attempt's (step-1) MAR carried.
            if mar_rewritten {
                let f = status_file.with_file_name("updatev3.manifest.txt");
                if let Err(e) = std::fs::write(&f, &manifest) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            if cfg.expect_signature_failure {
                let (pass, text) = signature_control(status_file.parent().unwrap_or(&run_dir), &outcome, &from_manifest);
                sig_results.push(pass);
                buf.push_str(&text);
                let f = status_file.with_file_name("signature-control.txt");
                if let Err(e) = std::fs::write(&f, &text) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }

            if outcome.tree_state == TreeState::Damaged {
                let install_in_snapshot = snapshot.join("install");
                // --chain-mar: step 2 is judged against (TO, TO2).
                let (sum_from, sum_to, sum_from_label, sum_to_label) =
                    match chain_ctx.as_ref().and_then(|c| c.last().next.as_ref()) {
                        Some(n) => (&to_manifest, &n.manifest, to_label.as_str(), n.label.as_str()),
                        None => (&from_manifest, &to_manifest, from_label.as_str(), to_label.as_str()),
                    };
                let hashes = chain_out.as_ref().map_or(&injected_hashes, |c| &c.injected);
                let summary_report = sum_from
                    .classify(sum_to, &install_in_snapshot, true, classify_ignore)
                    .and_then(|mut r| r.mark_injected(&install_in_snapshot, hashes).map(|_| r))
                    .unwrap_or_else(|e| {
                        buf.push_str(&format!("  warning: re-classify for summary failed: {e}\n"));
                        outcome.report.clone()
                    });
                if let Err(e) = summary_report.write_summary(&install_in_snapshot.join("file-status.txt"), sum_from_label, sum_to_label) {
                    buf.push_str(&format!("  warning: could not write file-status summary: {e}\n"));
                }
                damaged_dirs.push(snapshot.clone());
            }
            if lockout {
                lockout_dirs.push(if snapshot.exists() { snapshot.clone() } else { run_dir.clone() });
            }
            if chain_out.is_some() {
                let f = status_file.with_file_name("chain.txt");
                if let Err(e) = std::fs::write(&f, &buf) {
                    buf.push_str(&format!("  warning: could not write {}: {e}\n", f.display()));
                }
            }
            // O27: every record is written; drop the bulk of routine snapshots.
            if cfg.trim && snapshot.exists() {
                if iter == 1 || outcome.tree_state == TreeState::Damaged || lockout {
                    buf.push_str("  trim: kept in full (");
                    buf.push_str(if outcome.tree_state == TreeState::Damaged {
                        "DAMAGED"
                    } else if lockout {
                        "LOCKOUT"
                    } else {
                        "first attempt of this delay"
                    });
                    buf.push_str(")\n");
                } else {
                    buf.push_str(&trim_snapshot(&snapshot, sweep_session.is_some()));
                }
            }

            print!("{buf}");
        }
    }

    drop(install_root_created);
    if let Some(msg) = &stopped {
        println!("\n{msg}");
    }
    print_tally(&tally, cfg.split_dirty);
    if cfg.relaunch_check {
        print_relaunch_tally(&relaunch_tally, cfg.split_dirty);
    }
    // H1: the negative control's result is its exit code.
    if cfg.expect_signature_failure {
        let passed = sig_results.iter().filter(|p| **p).count();
        let all = passed == sig_results.len() && !sig_results.is_empty();
        println!(
            "\n--expect-signature-failure: {passed}/{} attempt(s) passed (stock updater refused the re-written MAR, \
             tree untouched): {}",
            sig_results.len(),
            if all { "PASS" } else { "FAIL" }
        );
        return Ok(if all { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }

    let damaged: Option<&PathBuf> = damaged_dirs.first();

    // --- 4. Report / verify ----------------------------------------------
    let code = report_damaged(cfg, &work, damaged, &damaged_dirs)?;
    let lockout_code = if !cfg.relaunch_check {
        code
    } else if lockout_dirs.is_empty() {
        println!("\nNo LOCKOUT reproduced this sweep (--relaunch-check).");
        ExitCode::FAILURE
    } else {
        println!("\n================ DOWNGRADE LOCKOUT REPRODUCED ================");
        println!("{} attempt(s) left a profile the installed build refuses to open:", lockout_dirs.len());
        for d in &lockout_dirs {
            println!("  {}", d.display());
        }
        ExitCode::SUCCESS
    };
    // --chain: the result of step 2 is the finding, not a pass/fail; exit 0
    // iff every chain ran end to end (step 1 killed at its discard, TO stamped
    // the profile, the step-2 updater exited on its own).
    if chain_ctx.is_some() {
        println!(
            "\n--chain: {} ran end to end{}",
            if chain_all_ok { "every attempt" } else { "NOT every attempt" },
            if chain_all_ok { "" } else { " (see the per-attempt `chain: end to end` lines)" }
        );
        return Ok(if chain_all_ok { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }
    Ok(lockout_code)
}

/// `--install-root` (I1) / `--profile-root` (SR-E2): a root directory this
/// run created is removed when the run ends (also on an error, e.g. a
/// `--fill-to` refusal) if it is empty. `.1` = the flag, for the message.
struct RemoveIfEmpty(Option<PathBuf>, &'static str);

impl Drop for RemoveIfEmpty {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            if std::fs::remove_dir(&dir).is_ok() {
                println!("\n{}: removed {} (created by this run, now empty)", self.1, dir.display());
            }
        }
    }
}

/// `--install-root` / `--profile-root`: `dir` made absolute (against `root`),
/// created if missing, canonical without the `\\?\` prefix (the updater
/// refuses a path that canonicalizes differently), and outside `work`.
/// Returns (path, created by this call).
fn canonical_root(dir: &Path, root: &Path, work: &Path, flag: &str) -> Result<(PathBuf, bool), String> {
    let abs = if dir.is_absolute() { dir.to_path_buf() } else { root.join(dir) };
    let created = !abs.exists();
    if created {
        std::fs::create_dir_all(&abs).map_err(|e| format!("{flag}: create {}: {e}", abs.display()))?;
    }
    let canon = std::fs::canonicalize(&abs).map_err(|e| format!("{flag}: {}: {e}", abs.display()))?;
    let text = canon.to_string_lossy().into_owned();
    let canon = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text));
    if canon.starts_with(work) || work.starts_with(&canon) {
        if created {
            let _ = std::fs::remove_dir(&canon);
        }
        return Err(format!("{flag} {}: must be outside {} (and not contain it)", canon.display(), work.display()));
    }
    Ok((canon, created))
}

/// H1 `--expect-signature-failure` (M0 negative control): did the stock
/// updater refuse the re-written MAR and leave the tree untouched? `dir` is
/// the attempt's snapshot (or run) directory. Returns (pass, report text).
fn signature_control(dir: &std::path::Path, outcome: &updater::Outcome, from_manifest: &manifest::Manifest) -> (bool, String) {
    let mut out = String::from("  signature control (--expect-signature-failure):\n");
    let log = std::fs::read_to_string(dir.join("patch").join("update.log")).unwrap_or_default();
    let msgs: Vec<&str> = log.lines().map(logscan::log_msg).collect();
    // CERT_VERIFY_ERROR (updatererrors.h): VerifySignature in UpdateThreadFunc.
    let sig_line = msgs.iter().any(|m| m.trim() == "failed: 19");
    let phase_lines = msgs
        .iter()
        .filter(|m| ["PREPARE ", "DRAFT ", "EXECUTE ", "FINISH "].iter().any(|p| m.starts_with(p)))
        .count();
    let status_ok = outcome.status == "failed: 19";
    out.push_str(&format!(
        "    update.log `failed: 19` (CERT_VERIFY_ERROR): {}; PREPARE/DRAFT/EXECUTE/FINISH lines: {phase_lines}; update.status: {}\n",
        if sig_line { "yes" } else { "NO" },
        outcome.status
    ));
    let install = dir.join("install");
    let mut diffs: Vec<String> = Vec::new();
    match manifest::Manifest::build(&install) {
        Ok(m) => {
            for (rel, h) in &from_manifest.files {
                match m.files.get(rel) {
                    None => diffs.push(format!("missing {rel}")),
                    Some(a) if a != h => diffs.push(format!("changed {rel}")),
                    Some(_) => {}
                }
            }
            for rel in m.files.keys().filter(|r| !from_manifest.files.contains_key(*r)) {
                diffs.push(format!("extra {rel}"));
            }
        }
        Err(e) => diffs.push(format!("could not fingerprint the tree: {e}")),
    }
    let drafts = updater::find_drafts(&install).unwrap_or_default();
    let residue: Vec<String> = outcome
        .backups
        .iter()
        .chain(drafts.iter())
        .cloned()
        .chain(outcome.tobedeleted.then(|| "tobedeleted\\".to_string()))
        .collect();
    out.push_str(&format!(
        "    tree vs FROM (sha256, every file): {}; residue: {}\n",
        if diffs.is_empty() { "identical".to_string() } else { format!("{} difference(s): {}", diffs.len(), diffs.join(", ")) },
        if residue.is_empty() { "none".to_string() } else { residue.join(", ") }
    ));
    let pass = sig_line && status_ok && phase_lines == 0 && diffs.is_empty() && residue.is_empty();
    out.push_str(&format!("    => {}\n", if pass { "PASS" } else { "FAIL" }));
    (pass, out)
}

/// `--scan-logs`: scan every log, print one line per hit; exit 0 if any hit.
fn scan_logs(paths: &[PathBuf]) -> Result<ExitCode, String> {
    let logs = logscan::collect_logs(paths)?;
    if logs.is_empty() {
        return Err("--scan-logs: no *update.log file found".to_string());
    }
    let (mut flagged, mut hits) = (0usize, 0usize);
    for log in &logs {
        let r = match logscan::scan_file(log) {
            Ok(r) => r,
            Err(e) => {
                println!("ERROR    {}: {e}", log.display());
                continue;
            }
        };
        let staged = if r.staged_sessions > 0 { format!(", {} staged session(s) skipped", r.staged_sessions) } else { String::new() };
        for h in &r.failed_restores {
            println!(
                "NOTRESTD {} | {} | line {}: {} | stale backup present, restore failed (not a hit)",
                log.display(),
                h.file,
                h.line_no,
                h.finish
            );
        }
        for h in &r.refused_restores {
            println!(
                "REFUSED  {} | {} | line {}: {} | stale backup present, restore refused by the updater (B1, not a hit)",
                log.display(),
                h.file,
                h.line_no,
                h.finish
            );
        }
        if r.hits.is_empty() {
            println!("clean    {} ({} FINISH lines{staged})", log.display(), r.finish_lines);
            continue;
        }
        flagged += 1;
        hits += r.hits.len();
        for h in &r.hits {
            println!(
                "HIT      {} | {} | line {}: {} | failure: {}",
                log.display(),
                h.file,
                h.line_no,
                h.describe(),
                h.failure.as_deref().unwrap_or("(no ### failed marker in this session)")
            );
        }
    }
    println!("
{} log(s) scanned, {flagged} flagged, {hits} hit(s).", logs.len());
    Ok(if flagged > 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// DAMAGED summary + optional `--verify`; the sweep's exit code without `--relaunch-check`.
fn report_damaged(
    cfg: &Config,
    work: &std::path::Path,
    damaged: Option<&PathBuf>,
    damaged_dirs: &[PathBuf],
) -> Result<ExitCode, String> {
    match damaged {
        Some(dir) => {
            println!("\n================ DAMAGED INSTALL REPRODUCED ================");
            if damaged_dirs.len() > 1 {
                println!("{} mismatched-version trees reproduced this sweep:", damaged_dirs.len());
                for d in damaged_dirs {
                    println!("  {}", d.display());
                }
                println!("\nVerifying / launching the first below.");
            }
            // `dir` is the snapshot root; the install tree is its `install\` subdir.
            let install = dir.join("install");
            println!("Mismatched-version install tree at:\n  {}", install.display());
            println!(
                "\nLaunch it to exercise the mismatched-version failure. This was built for\n\
                 bug 1681745 (mozilla::ErrorLoadingSheet), but the specific failure a given\n\
                 mixed-version tree hits depends on which files are mismatched:\n  \"{}\" --new-instance --profile <tmp-dir>",
                install.join("firefox.exe").display()
            );

            if cfg.verify {
                println!("\n== Verifying startup ==");
                let profile = work.join("verify-profile");
                let _ = std::fs::remove_dir_all(&profile);
                match updater::verify_startup(&install, &profile)? {
                    updater::StartupCheck::NoStart(code, text) => {
                        println!(
                            "firefox.exe from the mixed-version tree showed a startup message box and exited with code {code} (0x{:08X})
  -> NO-START (message box: {text})",
                            code as u32
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                    updater::StartupCheck::Exited(code) if code != 0 => {
                        println!(
                            "firefox.exe from the mixed-version tree exited early with code {code} (0x{:08X})\n  -> did NOT start normally (a mismatched-version failure)",
                            code as u32
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                    updater::StartupCheck::Exited(code) => {
                        println!("firefox.exe exited with code {code}; inconclusive from exit code alone -- launch it yourself to observe");
                        return Ok(ExitCode::SUCCESS);
                    }
                    updater::StartupCheck::StillRunning => {
                        println!("firefox.exe stayed running (started normally) -> no failure from this sample");
                        return Ok(ExitCode::FAILURE);
                    }
                    updater::StartupCheck::NoExe => {
                        println!("firefox.exe is missing from the tree
  -> cannot start (nothing to launch)");
                        return Ok(ExitCode::SUCCESS);
                    }
                    updater::StartupCheck::SpawnFailed(e) => {
                        println!("firefox.exe could not be started: {e}
  -> cannot start (Windows refused to load it)");
                        return Ok(ExitCode::SUCCESS);
                    }
                    updater::StartupCheck::Troubleshoot(t) => {
                        // SR-O15: the verify profile's startup-crash count, not the tree.
                        println!(
                            "firefox.exe restarted into Troubleshoot Mode: TROUBLESHOOT ({t})
  -> inconclusive (the profile's startup-crash count, not the tree; launch it yourself to observe)"
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        None => {
            println!("\nNo DAMAGED tree in this sweep -- the race is timing-dependent.");
            println!("Re-run, raise --iterations, or adjust --delays to hit it.");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// `--relaunch-check` on `run_dir/install` + `ffprofile/` (before the snapshot
/// rename), plus the `--allow-downgrade` control on a copy after a LOCKOUT.
fn relaunch_check(run_dir: &std::path::Path, outcome: &mut updater::Outcome, visible: bool) -> Result<(), String> {
    let install = updater::install_path(run_dir);
    let r = updater::relaunch_on_profile_ui(&install, &run_dir.join("ffprofile"), &[], None, visible)?;
    if r.verdict == updater::RelaunchVerdict::Lockout {
        let copy = run_dir.join("ffprofile-allow-downgrade");
        updater::remove_tree_retry(&copy)?;
        updater::copy_profile(&run_dir.join("ffprofile"), &copy)?;
        outcome.relaunch_control = Some(updater::relaunch_on_profile_ui(&install, &copy, &["--allow-downgrade"], None, visible)?);
    }
    outcome.relaunch = Some(r);
    Ok(())
}

/// `--chain-mar`: the third reference tree (TO2).
struct ChainNext {
    manifest: manifest::Manifest,
    label: String,
    /// (TO, TO2) stamps: step 2's FROM is TO.
    expected: profile::ExpectedStamps,
}

/// One `--chain` step after step 1 (step 2, or `--chain-next`'s step 3):
/// MAR, references and failure triggers, fixed for the sweep.
struct ChainStep {
    /// `same` / `complete` / the next version.
    label: String,
    mar: PathBuf,
    /// A next-version partial: judged against (TO, TO2) instead of (FROM, TO).
    next: Option<ChainNext>,
    /// `--staged` with `--chain`: step 2 is staged.
    staged: bool,
    block_draft: Option<String>,
    corrupt_sources: Vec<String>,
    /// `--chain-custom-updater` (step 2 only).
    custom_updater: Option<PathBuf>,
    /// `--chain-manifest-variant`: the edited manifest (step 2 only).
    manifest_text: Option<String>,
    /// `--chain-kill-at-discard` (O28, step 2 of 3): killed in `Finish(OK)`.
    kill: Option<updater::KillAtDiscard>,
}

/// `--chain`: the steps after step 1 (`steps[0]` = step 2).
struct ChainCtx {
    /// For run names: `same`, `complete-staged-then-157.0b2`, ...
    label: String,
    steps: Vec<ChainStep>,
}

impl ChainCtx {
    fn last(&self) -> &ChainStep {
        self.steps.last().expect("step 2")
    }
}

/// What `run_chain` hands back besides the last step's `Outcome`.
struct ChainOut {
    /// The earlier steps' reports and the chain lines, printed before the
    /// last step's report.
    prefix: String,
    end_to_end: bool,
    /// The last step's `--corrupt-source` hashes (for the DAMAGED summary).
    injected: Vec<(String, manifest::FileHash)>,
    /// `step2` or `step3`: where the last step's records go.
    last_step: &'static str,
}

/// `--chain` (G8), after step 1 (`--kill-at-discard`) returned `step1`:
/// record step 1 under `run_dir/step1/`, launch the tree's firefox.exe on
/// `ffprofile/` until it has the TO stamp (then kill it, as `--swap-test`
/// step 1), and run step 2 (and `--chain-next`'s step 3) with the installed
/// updater (`updater::chain_step2`), recording each step's
/// update.log/update.status under `run_dir/step<N>/`. The caller does the
/// last step's `--relaunch-check`, profile-status.txt and snapshot.
#[allow(clippy::too_many_arguments)]
fn run_chain(
    cfg: &Config,
    ctx: &ChainCtx,
    run_dir: &std::path::Path,
    run_name: &str,
    mut step1: updater::Outcome,
    from_manifest: &manifest::Manifest,
    to_manifest: &manifest::Manifest,
    expected: &profile::ExpectedStamps,
    from_label: &str,
    to_label: &str,
    classify_ignore: &[&str],
) -> Result<(updater::Outcome, ChainOut), String> {
    use std::fmt::Write;
    use std::time::Duration;
    let install = updater::install_path(run_dir);
    let ffprofile = run_dir.join("ffprofile");
    let patch = run_dir.join("patch");

    // 1. Step 1's verdicts and records.
    if cfg.relaunch_check && step1.profile.verdict == profile::ProfileVerdict::Ahead {
        relaunch_check(run_dir, &mut step1, cfg.relaunch_visible)?;
    }
    let mut buf = report(&format!("{run_name} [step 1]"), &step1, cfg.split_dirty);
    let step1_dir = run_dir.join("step1");
    save_step_records(&patch, &step1_dir, &step1, &mut buf);
    if step1.tree_state == TreeState::Damaged {
        match from_manifest.classify(to_manifest, &install, true, classify_ignore) {
            Ok(r) => {
                if let Err(e) = r.write_summary(&step1_dir.join("file-status.txt"), from_label, to_label) {
                    let _ = writeln!(buf, "  warning: step 1 file-status summary: {e}");
                }
            }
            Err(e) => {
                let _ = writeln!(buf, "  warning: step 1 re-classify: {e}");
            }
        }
    }

    // 2. TO on ffprofile/ until it stamps. A restore-phase kill (O23:
    // --kill-at-discard "firefox.exe " on a failed forward-order run) removes
    // firefox.exe during A's backup_restore, so there is no exe to stamp with;
    // skip the stamp and let step 2 (whose A restores firefox.exe from the
    // leftover alias backup L) run anyway.
    let stamped = if install.join("firefox.exe").exists() {
        println!("    chain: launching the tree's firefox.exe on ffprofile until it stamps {} ...", expected.to.version);
        updater::stamp_profile(&install, &ffprofile, &expected.to, Duration::from_secs(30), Duration::from_secs(3))?
    } else {
        println!("    chain: firefox.exe missing after step 1 (restore-phase kill); skipping the ffprofile stamp");
        let _ = writeln!(buf, "  chain: firefox.exe missing after step 1 (restore-phase kill): ffprofile not stamped, step 2 runs on the leftover backups");
        None
    };
    let stamp = profile::Stamp::read(&ffprofile).map_or("(none)".to_string(), |s| s.to_string());
    let backups_after = updater::find_backups(&install)?.len();
    let _ = writeln!(
        buf,
        "  chain: firefox.exe on ffprofile: {} (stamp now {stamp}); .moz-backup files before/after this launch: {} / {backups_after}",
        match stamped {
            Some(ms) => format!("TO stamp after {ms} ms, ran 3 s more, killed"),
            None => "NO TO stamp within 30 s".to_string(),
        },
        step1.backups.len(),
    );

    // 3. Step 2 (and 3) with the installed updater.
    let killed = step1.kill.as_ref().is_some_and(|k| k.killed_ms.is_some());
    let mut exited = true;
    // O28: every --chain-kill-at-discard step was killed at its discard.
    let mut later_killed = true;
    let mut last: Option<(updater::Outcome, Vec<(String, manifest::FileHash)>)> = None;
    let n_steps = ctx.steps.len() + 1;
    for (i, st) in ctx.steps.iter().enumerate() {
        let step_no = i + 2;
        if let Some((mut prev, _)) = last.take() {
            // An intermediate step (step 2 of 3): its verdicts and records.
            let prev_no = step_no - 1;
            if cfg.relaunch_check && prev.profile.verdict == profile::ProfileVerdict::Ahead {
                relaunch_check(run_dir, &mut prev, cfg.relaunch_visible)?;
            }
            buf.push_str(&report(&format!("{run_name} [step {prev_no}]"), &prev, cfg.split_dirty));
            let dir = run_dir.join(format!("step{prev_no}"));
            save_step_records(&patch, &dir, &prev, &mut buf);
            let stage = run_dir.join("stage");
            if stage.is_dir() {
                if let Err(e) = updater::rename_retry(&stage, &dir.join("stage")) {
                    let _ = writeln!(buf, "  warning: move stage\\ into {}: {e}", dir.display());
                }
            }
        }
        let updater_is = match manifest::hash_file(&install.join("updater.exe")) {
            Err(_) => "missing".to_string(),
            Ok(h) if to_manifest.files.get("updater.exe") == Some(&h) => format!("at TO, {to_label}"),
            Ok(h) if from_manifest.files.get("updater.exe") == Some(&h) => format!("at FROM, {from_label}"),
            Ok(_) => "matches neither FROM nor TO".to_string(),
        };
        let mut corrupt = Vec::new();
        for f in &st.corrupt_sources {
            corrupt.push(
                updater::corrupt_installed(&install, f, corrupt_offset)?
                    .ok_or_else(|| format!("--corrupt-source {f} (step {step_no}): missing or empty in the installed tree"))?,
            );
        }
        let inj = updater::Injections { stale_backups: &[], block_draft: st.block_draft.as_deref(), corrupt_sources: &corrupt, fill: None };
        let (m_from, m_to, exp2) = match &st.next {
            Some(n) => (to_manifest, &n.manifest, n.expected.clone()),
            None => (from_manifest, to_manifest, expected.clone()),
        };
        let _ = writeln!(
            buf,
            "  chain step {step_no}: {} ({}{}) with {}{}",
            st.label,
            st.mar.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()),
            if st.staged { ", staged" } else { "" },
            match &st.custom_updater {
                None => format!("the installed updater.exe ({updater_is})"),
                Some(p) => format!("--chain-custom-updater {} as updater-custom.exe (installed updater.exe: {updater_is})", p.display()),
            },
            match &st.next {
                Some(n) => format!("; judged against ({to_label}, {})", n.label),
                None => String::new(),
            }
        );
        if step_no > 2 {
            let backups = updater::find_backups(&install)?;
            let _ = writeln!(
                buf,
                "  chain step {step_no}: .moz-backup files in the install before it: {}{}",
                backups.len(),
                if backups.is_empty() { String::new() } else { format!(" ({})", backups.join(", ")) }
            );
        }
        println!(
            "    chain step {step_no}/{n_steps}: running the installed updater.exe on {}{} ...",
            st.mar.display(),
            if st.staged { " (staged)" } else { "" }
        );
        let mut o = updater::chain_step2(
            run_dir,
            &st.mar,
            st.staged,
            cfg.callback.then_some(cfg.callback_profile),
            &inj,
            m_from,
            m_to,
            &exp2,
            st.custom_updater.as_deref(),
            st.kill.as_ref(),
        )?;
        if st.kill.is_some() {
            later_killed &= o.kill.as_ref().is_some_and(|k| k.killed_ms.is_some());
        }
        if st.next.is_some() {
            // A third reference: files matching neither TO nor TO2 may be FROM's
            // (step 1's backups restored by a later rollback).
            let at_from: Vec<String> = o
                .report
                .corrupt
                .iter()
                .filter(|f| {
                    from_manifest.files.get(*f).is_some_and(|h| manifest::hash_file(&install.join(f)).ok().as_ref() == Some(h))
                })
                .cloned()
                .collect();
            if !at_from.is_empty() {
                let _ = writeln!(
                    buf,
                    "  chain step {step_no}: {} file(s) matching neither {to_label} nor the next version are at FROM ({from_label}): {}",
                    at_from.len(),
                    at_from.join(", ")
                );
                if at_from.iter().any(|f| f.eq_ignore_ascii_case("firefox.exe")) {
                    o.profile.override_installed(&expected.from.version);
                    let _ = writeln!(buf, "  chain step {step_no}: firefox.exe is FROM's: profile judged against {}", expected.from.version);
                }
            }
        }
        exited &= st.kill.is_some() || o.exit != -1;
        last = Some((o, inj.injected_hashes()));
    }
    let (last_outcome, injected) = last.expect("step 2");
    let last_step = if n_steps == 3 { "step3" } else { "step2" };
    let last_dir = run_dir.join(last_step);
    for name in ["update.log", "update.status"] {
        if let Err(e) = std::fs::create_dir_all(&last_dir).and_then(|_| std::fs::copy(patch.join(name), last_dir.join(name))) {
            let _ = writeln!(buf, "  warning: save {last_step} {name}: {e}");
        }
    }
    // H3-run: the edited manifest step 2's MAR carried.
    if let Some(text) = ctx.steps.first().and_then(|st| st.manifest_text.as_ref()) {
        let f = run_dir.join("step2").join("updatev3.manifest.txt");
        if let Err(e) = std::fs::create_dir_all(run_dir.join("step2")).and_then(|_| std::fs::write(&f, text)) {
            let _ = writeln!(buf, "  warning: write {}: {e}", f.display());
        }
    }
    let end_to_end = killed && stamped.is_some() && exited && later_killed;
    let _ = writeln!(
        buf,
        "  chain: end to end: {}",
        if end_to_end {
            "yes".to_string()
        } else {
            format!(
                "NO (step 1 killed at the discard: {}; TO stamped: {}; every later updater exited on its own: {}{})",
                killed,
                stamped.is_some(),
                exited,
                if ctx.steps.iter().any(|s| s.kill.is_some()) { format!("; step 2 killed at the discard: {later_killed}") } else { String::new() }
            )
        }
    );
    Ok((last_outcome, ChainOut { prefix: buf, end_to_end, injected, last_step }))
}

/// `--chain`: copy step 1's update.log / update.status from `patch` into
/// `dir` and write its profile-status.txt, kill-at-discard.txt and
/// stale-backup.txt there (warnings go to `buf`).
fn save_step_records(patch: &std::path::Path, dir: &std::path::Path, o: &updater::Outcome, buf: &mut String) {
    use std::fmt::Write;
    if let Err(e) = std::fs::create_dir_all(dir) {
        let _ = writeln!(buf, "  warning: create {}: {e}", dir.display());
        return;
    }
    for name in ["update.log", "update.status"] {
        if let Err(e) = std::fs::copy(patch.join(name), dir.join(name)) {
            let _ = writeln!(buf, "  warning: save {name} into {}: {e}", dir.display());
        }
    }
    let mut files = vec![("profile-status.txt", profile_status_text(o))];
    if let Some(k) = &o.kill {
        files.push(("kill-at-discard.txt", format!("{}update.status: {}\n", k.render(), o.status)));
    }
    if let Some(inj) = &o.injections {
        files.push(("stale-backup.txt", format!("{}{}", inj.render(), o.log_scan.render())));
    }
    if let Some(st) = &o.staged {
        files.push(("staged.txt", format!("{}final install: status={} exit={}\n", st.render(), o.status, o.exit)));
    }
    for (name, text) in files {
        if let Err(e) = std::fs::write(dir.join(name), text) {
            let _ = writeln!(buf, "  warning: write {}\\{name}: {e}", dir.display());
        }
    }
}

/// `--swap-test` (test D0): TO stamps a profile, the install is replaced by
/// FROM at the same path, FROM is relaunched on it (expect LOCKOUT), plus the
/// `--allow-downgrade` and fresh-profile controls (expect STARTED).
fn swap_test(
    swap: &std::path::Path,
    from_base: &std::path::Path,
    to_base: &std::path::Path,
    expected: &profile::ExpectedStamps,
) -> Result<ExitCode, String> {
    use std::time::Duration;
    use updater::RelaunchVerdict::{Lockout, Started};

    println!("\n== Swap test (D0) in {} ==", swap.display());
    updater::remove_tree_retry(swap)?;
    let install = swap.join("install");
    let ffprofile = swap.join("ffprofile");
    let mut out = String::new();
    let mut log = |s: String| {
        print!("{s}");
        out.push_str(&s);
    };
    log(format!("FROM stamp: {}\nTO stamp:   {}\n", expected.from, expected.to));

    // 1. TO stamps the profile.
    updater::copy_tree(to_base, &install)?;
    updater::new_harness_profile(&ffprofile)?;
    let stamped = updater::stamp_profile(
        &install,
        &ffprofile,
        &expected.to,
        Duration::from_secs(30),
        Duration::from_secs(3),
    )?;
    let got = profile::Stamp::read(&ffprofile).map_or("(none)".to_string(), |s| s.to_string());
    match stamped {
        Some(ms) => log(format!("\n[1] TO on a fresh profile: stamped {got} after {ms} ms (ran 3 s more, killed)\n")),
        None => log(format!("\n[1] TO on a fresh profile: FAILED, no TO stamp within 30 s (stamp: {got})\n")),
    }

    // 2. Replace the install with FROM at the same path; relaunch on the profile.
    updater::remove_tree_retry(&install)?;
    updater::copy_tree(from_base, &install)?;
    let r2 = updater::relaunch_on_profile(&install, &ffprofile, &[], None)?;
    log(format!("\n[2] FROM relaunched on the TO-stamped profile (expect LOCKOUT):\n{}", r2.render()));

    // 3. Control A: --allow-downgrade on a copy of the profile.
    let copy = swap.join("ffprofile-allow-downgrade");
    updater::copy_profile(&ffprofile, &copy)?;
    let r3 = updater::relaunch_on_profile(&install, &copy, &["--allow-downgrade"], None)?;
    let r3_rewritten = r3.stamp_after.as_ref() == Some(&expected.from);
    log(format!(
        "\n[3] control A: FROM --allow-downgrade on a profile copy (expect STARTED, stamp -> FROM):\n{}  stamp rewritten to FROM: {}\n",
        r3.render(),
        if r3_rewritten { "yes" } else { "NO" }
    ));

    // 4. Control B: FROM on a fresh profile.
    let fresh = swap.join("ffprofile-fresh");
    updater::new_harness_profile(&fresh)?;
    let r4 = updater::relaunch_on_profile(&install, &fresh, &[], None)?;
    log(format!("\n[4] control B: FROM on a fresh profile (expect STARTED):\n{}", r4.render()));

    let pass = stamped.is_some()
        && r2.verdict == Lockout
        && r3.verdict == Started
        && r3_rewritten
        && r4.verdict == Started;
    log(format!(
        "\nSwap test: {} (step 2 = {}, control A = {}, control B = {})\n",
        if pass { "PASS" } else { "FAIL" },
        r2.verdict.label(),
        r3.verdict.label(),
        r4.verdict.label()
    ));
    let summary = swap.join("swap-test.txt");
    std::fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
    println!("Wrote {}", summary.display());
    Ok(if pass { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// `--split-dirty` tally row / report label for `Outcome::dirt_only_updater`.
const DIRTY_ONLY_UPDATER: &str = "UPDATED-DIRTY (only tobedeleted\\updater.exe)";

/// Tally rows; `split` adds the `DIRTY_ONLY_UPDATER` row after UPDATED-DIRTY.
fn tally_states(split: bool) -> Vec<&'static str> {
    let mut v = vec!["UPDATED", "UPDATED-DIRTY", "ROLLBACK", "DAMAGED"];
    if split {
        v.insert(2, DIRTY_ONLY_UPDATER);
    }
    v
}

fn report(run_name: &str, o: &updater::Outcome, split_dirty: bool) -> String {
    use std::fmt::Write;
    let state = match o.tree_state {
        TreeState::Updated => "UPDATED (clean)",
        TreeState::RollbackOk => "ROLLBACK-OK",
        TreeState::UpdatedDirty if split_dirty && o.dirt_only_updater => DIRTY_ONLY_UPDATER,
        TreeState::UpdatedDirty => "UPDATED-DIRTY",
        TreeState::Damaged => "DAMAGED",
    };
    let mut s = String::new();
    let crash_tag = if o.crashreporter_found { " [crashreporter.exe detected — Firefox crashed on startup]" } else { "" };
    let _ = writeln!(
        s,
        "  {run_name}: status={} exit={} tree={state} ({} files at target){crash_tag}\n    phase at launch: {}",
        o.status,
        o.exit,
        o.report.updated.len(),
        o.phase_at_launch,
    );
    if let Some(f) = &o.hold {
        let _ = writeln!(s, "    hold: {f} (held without FILE_SHARE_DELETE from before updater start to updater exit)");
    }
    // O11: only a stray that did not run is named in the report.
    if let Some(st) = o.stray.as_ref().filter(|st| st.failed()) {
        let _ = writeln!(s, "    {}", st.render());
    }
    if let Some(sb) = &o.stray_before {
        let _ = write!(s, "    {}", indent(&sb.render(), "    "));
    }
    if let Some(p) = &o.pause {
        let _ = writeln!(s, "    {}", p.render());
    }
    if let Some(inj) = &o.injections {
        let _ = write!(s, "    {}", indent(&inj.render(), "    "));
    }
    if let Some(k) = &o.kill {
        let _ = write!(s, "    {}", indent(&k.render(), "    "));
    }
    if let Some(st) = &o.staged {
        let _ = write!(s, "    {}", indent(&st.render(), "    "));
    }
    if let Some(sc) = &o.scanner {
        let _ = write!(s, "    {}", indent(&sc.render(false), "    "));
    }
    if let Some(cb) = &o.callback {
        let _ = write!(s, "    {}", indent(&cb.render(), "    "));
    }
    let _ = writeln!(s, "    {}", profile_line(o));
    let _ = write!(s, "    {}", indent(&o.log_scan.render(), "    "));
    if let Some(r) = &o.relaunch {
        let _ = write!(s, "    {}", indent(&r.render(), "    "));
    }
    if let Some(r) = &o.relaunch_control {
        let _ = write!(s, "    control --allow-downgrade (profile copy): {}", indent(&r.render(), "    "));
    }
    if o.tree_state == TreeState::Damaged {
        for f in &o.report.stale {
            let _ = writeln!(s, "    STALE(from) : {f}");
        }
        for f in &o.report.injected {
            let _ = writeln!(s, "    INJECTED    : {f} (--corrupt-source, judged at-FROM)");
        }
        for f in &o.report.corrupt {
            let _ = writeln!(s, "    CORRUPT     : {f}");
        }
        for f in &o.report.destroyed {
            let _ = writeln!(s, "    DESTROYED   : {f}");
        }
    }
    // J1: a residue name with a space (MX's alias slot) is quoted.
    let residue = |f: &str| if f.contains(' ') { format!("{f:?} (alias slot)") } else { f.to_string() };
    for f in &o.backups {
        let _ = writeln!(s, "    BACKUP      : {}", residue(f));
    }
    for f in &o.drafts {
        let _ = writeln!(s, "    DRAFT       : {}", residue(f));
    }
    if o.tobedeleted {
        let _ = writeln!(s, "    tobedeleted\\ present (in-use backups queued for reboot removal)");
    }
    s
}

/// `profile: stamp=<version> (<source>) exe=.. xul=.. -> <VERDICT>; stamped at +<ms> during: <log line>`.
fn profile_line(o: &updater::Outcome) -> String {
    let p = &o.profile;
    let stamp = p.stamp.as_ref().map_or("(none)", |s| s.version.as_str());
    let when = match (o.stamp_elapsed_ms, &o.phase_at_stamp) {
        (Some(ms), Some(line)) => format!("; stamped at +{ms}ms during: {line}"),
        _ if p.stamp.is_some() => "; stamped at: (not observed)".to_string(),
        _ => String::new(),
    };
    format!(
        "profile: stamp={stamp} ({:?}) exe={:?} xul={:?} -> {}{when}",
        p.source,
        p.exe,
        p.xul,
        p.verdict.label()
    )
}

/// Contents of `<snapshot>/profile-status.txt`.
fn profile_status_text(o: &updater::Outcome) -> String {
    let mut s = o.profile.render();
    match (o.stamp_elapsed_ms, &o.phase_at_stamp) {
        (Some(ms), Some(line)) => s.push_str(&format!("  stamp first seen: +{ms}ms after stray launch\n  update.log at stamp: {line}\n")),
        _ => s.push_str("  stamp first seen: (not observed during the attempt)\n"),
    }
    s.push_str(&format!("  update.log at stray launch: {}\n", o.phase_at_launch));
    if let Some(st) = &o.stray {
        s.push_str(&format!("  {}\n", st.render()));
    }
    if let Some(sb) = &o.stray_before {
        s.push_str(&format!("  {}", indent(&sb.render(), "  ")));
    }
    if let Some(p) = &o.pause {
        s.push_str(&format!("  {}\n", p.render()));
    }
    if let Some(cb) = &o.callback {
        s.push_str(&format!("  {}", indent(&cb.render(), "  ")));
    }
    if let Some(r) = &o.relaunch {
        s.push_str(&format!("  {}", indent(&r.render(), "  ")));
    }
    if let Some(r) = &o.relaunch_control {
        s.push_str(&format!("  control --allow-downgrade (profile copy): {}", indent(&r.render(), "  ")));
    }
    s.push_str(&format!("  {}", indent(&o.log_scan.render(), "  ")));
    s
}

/// Prefix every line after the first with `pad` (a trailing newline stays bare).
fn indent(text: &str, pad: &str) -> String {
    let body = text.strip_suffix('\n').unwrap_or(text);
    format!("{}\n", body.replace('\n', &format!("\n{pad}")))
}

/// Counts per (tree state x profile verdict) row x relaunch verdict column
/// (`-` = no relaunch: the attempt was not AHEAD). Empty rows are skipped.
fn print_relaunch_tally(
    tally: &[(&'static str, profile::ProfileVerdict, Option<updater::RelaunchVerdict>)],
    split_dirty: bool,
) {
    use profile::ProfileVerdict::{Ahead, NoStamp, NotAhead};
    use updater::RelaunchVerdict::{Crashed, Exited, Lockout, NoExe, NoStart, Started, Troubleshoot};
    if tally.is_empty() {
        return;
    }
    let cols =
        [Some(Lockout), Some(Started), Some(Crashed), Some(NoStart), Some(Exited), Some(NoExe), Some(Troubleshoot), None];
    let states = tally_states(split_dirty);
    let w = states.iter().map(|s| s.len() + " x NOT-AHEAD".len() + 1).max().unwrap_or(0).max(26);
    println!("\n== Tally: tree state x profile verdict x relaunch verdict ({} attempts) ==", tally.len());
    print!("  {:<w$}", "");
    // Column widths: 9, wider for a longer label (TROUBLESHOOT, SR-O15).
    let cw: Vec<usize> = cols.iter().map(|c| c.map_or(1, |v| v.label().len()).max(8) + 1).collect();
    for (c, cw) in cols.iter().zip(&cw) {
        print!("{:>cw$}", c.map_or("-", |v| v.label()));
    }
    println!();
    for state in states {
        for pv in [Ahead, NotAhead, NoStamp] {
            let row: Vec<usize> = cols
                .iter()
                .map(|c| tally.iter().filter(|(s, v, r)| *s == state && *v == pv && r == c).count())
                .collect();
            if row.iter().all(|&n| n == 0) {
                continue;
            }
            print!("  {:<w$}", format!("{state} x {}", pv.label()));
            for (n, cw) in row.iter().zip(&cw) {
                print!("{n:>cw$}");
            }
            println!();
        }
    }
}

/// Counts per (tree state x profile verdict).
fn print_tally(tally: &[(&'static str, profile::ProfileVerdict)], split_dirty: bool) {
    use profile::ProfileVerdict::{Ahead, NoStamp, NotAhead};
    if tally.is_empty() {
        return;
    }
    let verdicts = [Ahead, NotAhead, NoStamp];
    let states = tally_states(split_dirty);
    let w = states.iter().map(|s| s.len() + 2).max().unwrap_or(0).max(15);
    println!("\n== Tally: tree state x profile verdict ({} attempts) ==", tally.len());
    print!("  {:<w$}", "");
    for v in verdicts {
        print!("{:>11}", v.label());
    }
    println!();
    for state in states {
        print!("  {state:<w$}");
        for v in verdicts {
            let c = tally.iter().filter(|(s, tv)| *s == state && *tv == v).count();
            print!("{c:>11}");
        }
        println!();
    }
}

fn nth_quoted(s: &str, n: usize) -> Option<&str> {
    let mut rest = s;
    for i in 0..=n {
        rest = rest.trim_start();
        rest = rest.strip_prefix('"')?;
        let end = rest.find('"')?;
        if i == n {
            return Some(&rest[..end]);
        }
        rest = &rest[end + 1..];
    }
    None
}

/// `--stale-backup`: validate each FILE[=SRC] and build its planted content
/// (SRC's bytes, or FILE's FROM content + a marker).
fn build_stale_backups(
    cfg: &Config,
    manifest: &str,
    root: &std::path::Path,
    from_base: &std::path::Path,
    from_manifest: &manifest::Manifest,
    to_manifest: &manifest::Manifest,
) -> Result<Vec<updater::StaleBackup>, String> {
    let mut out: Vec<updater::StaleBackup> = Vec::new();
    for (file, src) in &cfg.stale_backups {
        // J1: `"FILE "` (--stale-alias-backup) plants `FILE .moz-backup`; its
        // content is judged against FILE (the Win32 name the alias opens).
        let ident = logscan::win_ident(file);
        let i = manifest_index(manifest, file).or_else(|| manifest_index(manifest, ident)).ok_or_else(|| {
            format!("--stale-backup {file}: not a target in updatev3.manifest (see the listing above)")
        })?;
        if out.iter().any(|sb| sb.file == *file) {
            return Err(format!("--stale-backup {file}: given twice"));
        }
        let (bytes, source) = match src {
            Some(src) => {
                let path = if src.is_absolute() { src.clone() } else { root.join(src) };
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("--stale-backup {file}={}: {e}", src.display()))?;
                (bytes, format!("copy of {}", src.display()))
            }
            None => {
                let path = from_base.join(ident.replace('/', "\\"));
                let mut bytes = std::fs::read(&path).map_err(|e| {
                    format!("--stale-backup {file}: no SRC given and FROM has no {ident} to mark ({e})")
                })?;
                bytes.extend_from_slice(updater::STALE_BACKUP_MARKER);
                (bytes, "FROM content + marker".to_string())
            }
        };
        let hash = manifest::hash_bytes(&bytes);
        let key = ident.replace('/', "\\");
        for (m, which) in [(from_manifest, "FROM"), (to_manifest, "TO")] {
            if m.files.get(&key) == Some(&hash) {
                return Err(format!(
                    "--stale-backup {file}: the planted content is identical to {file}'s {which} content, \
                     so a restore could not be told apart; pick another SRC"
                ));
            }
        }
        // The adaptive / --launch-during and --pause-at <FILE> triggers wait for
        // FILE.moz-backup, which a planted backup satisfies before the updater starts.
        // (G12: the --pause-at FILE trigger also drives --probe-open /
        // --hold-at-trigger, which may come with --no-stray.)
        if !cfg.no_stray || cfg.pause_at.is_some() {
            let conflict = match &cfg.pause_at {
                Some(updater::PauseAt::File(f)) => (f == file).then(|| format!("--pause-at {f}")),
                Some(_) => None,
                None if cfg.stray_before => None,
                None => {
                    let target = cfg.launch_during.as_deref().unwrap_or("dxcompiler.dll");
                    (target == file && cfg.delays_ms.contains(&0))
                        .then(|| format!("the adaptive (--delays 0) stray trigger on {target}"))
                }
            };
            if let Some(c) = conflict {
                return Err(format!(
                    "--stale-backup {file}: {c} waits for {file}.moz-backup, which the planted backup \
                     satisfies at once; add --no-stray or pick another trigger"
                ));
            }
        }
        let (flag, name) = if file.as_str() != ident {
            ("--stale-alias-backup", format!("{:?}", format!("{file}.moz-backup")))
        } else {
            ("--stale-backup", format!("{file}.moz-backup"))
        };
        println!(
            "{flag} {ident}: manifest instruction #{i}; planting {name} = {source} ({} bytes, sha256 {})",
            bytes.len(),
            manifest::bytes_to_hex(&hash.sha256)
        );
        out.push(updater::StaleBackup { file: file.clone(), source, bytes, hash });
    }
    Ok(out)
}

/// `--corrupt-source`: offset flipped in FILE. Past the PE headers for a PE
/// image (`SizeOfHeaders` is 0x400 in Mozilla's binaries), else the middle.
fn corrupt_offset(bytes: &[u8]) -> u64 {
    const PE_OFFSET: usize = 0x1000;
    if bytes.starts_with(b"MZ") && bytes.len() > PE_OFFSET {
        PE_OFFSET as u64
    } else {
        (bytes.len() / 2) as u64
    }
}

/// `--corrupt-source`: validate each FILE (a `patch` target of this MAR,
/// present in FROM) and compute its injected content's hash.
fn build_corrupt_sources(
    cfg: &Config,
    manifest: &str,
    from_base: &std::path::Path,
    from_manifest: &manifest::Manifest,
    to_manifest: &manifest::Manifest,
) -> Result<Vec<updater::CorruptSource>, String> {
    let mut out: Vec<updater::CorruptSource> = Vec::new();
    for file in &cfg.corrupt_sources {
        let ops = manifest_ops(manifest, file);
        if !ops.iter().any(|op| matches!(*op, "patch" | "patch-if")) {
            return Err(format!(
                "--corrupt-source {file}: must be a patch target in updatev3.manifest (found: {})",
                if ops.is_empty() { "not a target".to_string() } else { ops.join(", ") }
            ));
        }
        if out.iter().any(|c| c.file == *file) {
            return Err(format!("--corrupt-source {file}: given twice"));
        }
        let path = from_base.join(file.replace('/', "\\"));
        let mut bytes = std::fs::read(&path).map_err(|e| format!("--corrupt-source {file}: read FROM {}: {e}", path.display()))?;
        if bytes.is_empty() {
            return Err(format!("--corrupt-source {file}: FROM file is empty, no byte to flip"));
        }
        let offset = corrupt_offset(&bytes);
        bytes[offset as usize] ^= 0xFF;
        let byte = bytes[offset as usize];
        let hash = manifest::hash_bytes(&bytes);
        drop(bytes);
        let key = file.replace('/', "\\");
        for (m, which) in [(from_manifest, "FROM"), (to_manifest, "TO")] {
            if m.files.get(&key) == Some(&hash) {
                return Err(format!("--corrupt-source {file}: the flipped content equals {file}'s {which} content"));
            }
        }
        println!(
            "--corrupt-source {file}: manifest instruction #{} ({}); flipping the byte at offset {offset} \
             (injected sha256 {})",
            manifest_index(manifest, file).unwrap_or(0),
            ops.join(", "),
            manifest::bytes_to_hex(&hash.sha256)
        );
        out.push(updater::CorruptSource { file: file.clone(), offset, byte, hash });
    }
    Ok(out)
}

/// `--fill-to FILE` (I1): what the updater writes on the install volume
/// before FILE's new content, in order (see `updater::FillSpec`): the
/// callback copy, every patch file (PREPARE writes them all to
/// `updating\<N>.patch`, kept until the end), then the --to size of each
/// patch/add action before FILE's (DRAFT drafts for 156+, EXECUTE writes for
/// older updaters; the old files stay as backups until Finish either way).
/// The `-if` conditions are judged on the FROM tree.
fn fill_spec(
    file: &str,
    manifest: &str,
    mar: &std::path::Path,
    from: &manifest::Manifest,
    to: &manifest::Manifest,
    callback: bool,
    planted: &[String],
) -> Result<updater::FillSpec, String> {
    let want = file.replace('\\', "/");
    // J1: by Win32 identity (MX's alias `"firefox.exe "` writes firefox.exe);
    // the `-if` tests also see the planted --stale-backup files (MX's P/A).
    let key = |p: &str| logscan::win_ident(p).replace('/', "\\");
    let in_from = |p: &str| {
        from.files.contains_key(&key(p)) || planted.iter().any(|q| q.replace('\\', "/").eq_ignore_ascii_case(&p.replace('\\', "/")))
    };
    let to_size = |p: &str| to.files.get(&key(p)).map(|h| h.size);
    let ops = manifest_ops(manifest, file);
    if !ops.iter().any(|op| matches!(*op, "patch" | "patch-if" | "add" | "add-if" | "add-if-not")) {
        return Err(format!(
            "--fill-to {file}: must be a patch/add target in updatev3.manifest (found: {})",
            if ops.is_empty() { "not a target".to_string() } else { ops.join(", ") }
        ));
    }
    let file_size = to_size(&want).ok_or_else(|| format!("--fill-to {file}: not in the --to reference tree"))?;
    let mut writes: Vec<(String, u64)> = Vec::new();
    if callback {
        if let Some(h) = from.files.get("firefox.exe") {
            writes.push(("firefox.exe.moz-callback".to_string(), h.size));
        }
    }
    let split = |line: &str| -> Option<(String, String)> {
        let (op, rest) = line.trim().split_once(|c: char| c.is_ascii_whitespace())?;
        Some((op.to_string(), rest.to_string()))
    };
    let mut patches: Vec<String> = Vec::new();
    for line in manifest.lines() {
        let Some((op, rest)) = split(line) else { continue };
        let name = match op.as_str() {
            "patch" => nth_quoted(&rest, 0),
            "patch-if" if nth_quoted(&rest, 0).is_some_and(|t| in_from(t)) => nth_quoted(&rest, 1),
            _ => None,
        };
        if let Some(n) = name {
            patches.push(n.to_string());
        }
    }
    let names: Vec<&str> = patches.iter().map(String::as_str).collect();
    let sizes = mar::entry_sizes(mar, &names)?;
    for (i, n) in patches.iter().enumerate() {
        writes.push((format!("updating\\{i}.patch"), sizes.get(n).copied().unwrap_or(0)));
    }
    for line in manifest.lines() {
        let Some((op, rest)) = split(line) else { continue };
        let Some(target) = manifest_target_file(line) else { continue };
        let writes_new = match op.as_str() {
            "patch" | "add" => true,
            "patch-if" | "add-if" => nth_quoted(&rest, 0).is_some_and(|t| in_from(t)),
            "add-if-not" => nth_quoted(&rest, 0).is_some_and(|t| !in_from(t)),
            _ => false,
        };
        if !writes_new {
            continue;
        }
        if logscan::win_ident(&target.replace('\\', "/")) == want {
            break;
        }
        writes.push((target.to_string(), to_size(target).unwrap_or(0)));
    }
    Ok(updater::FillSpec { file: want, writes_before: writes, file_size, slack: 0 })
}

/// Ops (`patch`, `add`, ...) of every instruction targeting `file` (`/` or `\`).
fn manifest_ops<'a>(manifest: &'a str, file: &str) -> Vec<&'a str> {
    let want = file.replace('\\', "/");
    manifest
        .lines()
        .filter(|l| manifest_target_file(l).is_some_and(|t| t.replace('\\', "/") == want))
        .filter_map(|l| l.split_whitespace().next())
        .collect()
}

fn manifest_target_file(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let (op, rest) = trimmed.split_once(|c: char| c.is_ascii_whitespace())?;
    match op {
        // patch "patchfile" "target"
        "patch" => nth_quoted(rest, 1),
        // patch-if "testfile" "patchfile" "target"
        "patch-if" => nth_quoted(rest, 2),
        // add-if[-not] "testfile" "target"
        "add-if" | "add-if-not" => nth_quoted(rest, 1),
        // add/remove/rmdir "target"
        "add" | "remove" | "rmdir" | "rmrfdir" => nth_quoted(rest, 0),
        _ => None,
    }
}

/// Whether the manifest's `type` line is `type "complete"` (the updater then
/// runs the installed FROM `precomplete` first).
fn manifest_is_complete(manifest: &str) -> bool {
    manifest
        .lines()
        .find(|l| l.trim().starts_with("type "))
        .is_some_and(|l| nth_quoted(l.trim().trim_start_matches("type"), 0) == Some("complete"))
}

/// 1-based index of the first instruction targeting `file` (`/` or `\`),
/// not counting the `type` line (the A3 convention).
fn manifest_index(manifest: &str, file: &str) -> Option<usize> {
    let want = file.replace('\\', "/");
    manifest
        .lines()
        .filter_map(manifest_target_file)
        .position(|t| t.replace('\\', "/") == want)
        .map(|i| i + 1)
}

/// G7: targets (`/`-separated) of the actions that create a `.moz-backup` in
/// a non-staged update, in action-list (= `Finish(OK)`) order: the FROM
/// `precomplete` REMOVEFILEs first (complete updates, `AddPreCompleteActions`),
/// then the manifest. Simulates which files exist: `remove`/`patch` back up an
/// existing file, `add` backs up a file that exists at that point (not one a
/// precomplete REMOVEFILE already moved away), `add-if-not` skips an existing
/// file, `rmdir` makes no backup.
/// J1: the conditional actions (`add-if`, `add-if-not`, `patch-if`) are
/// decided on the tree at Prepare (FROM plus `planted`, the `--stale-backup`
/// files, `/`-separated), before any action ran; existence is by Win32
/// identity (MX's alias `"firefox.exe "` opens `firefox.exe`), and the
/// returned target keeps the name as written (its backup is
/// `firefox.exe .moz-backup`).
/// `--kill-at-discard` / `--chain-kill-at-discard` (O28): resolve FILE (or
/// `first`) to a backup-creating action of `manifest` (after `precomplete`'s
/// removes, on a tree with `tree`'s files plus `planted`) and predict the
/// leftover backups (FILE's action and every later one, forward order).
fn resolve_kill_at_discard(
    flag: &str,
    label: &str,
    manifest: &str,
    precomplete: Option<&str>,
    tree: &manifest::Manifest,
    planted: &[String],
) -> Result<updater::KillAtDiscard, String> {
    let actions = backup_creating_actions(manifest, precomplete, tree, planted);
    // FILE as written first (`"firefox.exe "` for MX's alias slot), then by
    // Win32 identity (`firefox.exe` finds whichever slot runs).
    let pos = if label == "first" {
        (!actions.is_empty()).then_some(0)
    } else {
        actions
            .iter()
            .position(|t| t == label)
            .or_else(|| actions.iter().position(|t| logscan::win_ident(t) == logscan::win_ident(label)))
    }
    .ok_or_else(|| {
        format!(
            "{flag} {label}: no action of this update creates {label}.moz-backup \
             (it must be a patch/add/remove target that exists in the tree it applies to)"
        )
    })?;
    let file = actions[pos].clone();
    let mut predicted: Vec<String> =
        actions[pos..].iter().map(|t| format!("{}.moz-backup", t.replace('/', "\\"))).collect();
    predicted.sort();
    predicted.dedup();
    println!(
        "{flag} {label}: {file} = backup-creating action {} of {} (forward Finish order{}); \
         predicted leftovers ({}): {}",
        pos + 1,
        actions.len(),
        if precomplete.is_some() { ", precomplete REMOVEFILEs first" } else { "" },
        predicted.len(),
        predicted.join(", ")
    );
    Ok(updater::KillAtDiscard { label: label.to_string(), file, predicted })
}

fn backup_creating_actions(
    manifest: &str,
    precomplete: Option<&str>,
    from_manifest: &manifest::Manifest,
    planted: &[String],
) -> Vec<String> {
    let lower = |s: &str| logscan::win_ident(&s.replace('\\', "/")).to_ascii_lowercase();
    let mut exists: std::collections::HashSet<String> = from_manifest.files.keys().map(|k| lower(k)).collect();
    exists.extend(planted.iter().map(|p| lower(p)));
    let at_prepare = exists.clone();
    let mut out = Vec::new();
    for line in precomplete.into_iter().flat_map(str::lines).chain(manifest.lines()) {
        let Some(target) = manifest_target_file(line) else { continue };
        let t = target.replace('\\', "/");
        let key = lower(&t);
        let op = line.split_whitespace().next().unwrap_or("");
        let test = || nth_quoted(line.trim().split_once(|c: char| c.is_ascii_whitespace()).map_or("", |(_, r)| r), 0).map(lower);
        let runs = match op {
            "add-if" | "patch-if" => test().is_some_and(|f| at_prepare.contains(&f)),
            "add-if-not" => test().is_some_and(|f| !at_prepare.contains(&f)),
            _ => true,
        };
        if !runs {
            continue;
        }
        match op {
            "remove" => {
                if exists.remove(&key) {
                    out.push(t);
                }
            }
            "patch" | "patch-if" => {
                if exists.contains(&key) {
                    out.push(t);
                }
            }
            "add" | "add-if" | "add-if-not" => {
                if exists.contains(&key) {
                    out.push(t);
                }
                exists.insert(key);
            }
            _ => {}
        }
    }
    out
}

fn reorder_manifest(manifest: &str, apply_first: &[String], apply_last: &[String]) -> String {
    let lines: Vec<&str> = manifest.lines().collect();
    let mut preamble: Vec<&str> = Vec::new();
    let mut first_buckets: Vec<Vec<&str>> = vec![vec![]; apply_first.len()];
    let mut last_buckets: Vec<Vec<&str>> = vec![vec![]; apply_last.len()];
    let mut middle: Vec<&str> = Vec::new();

    for line in &lines {
        if line.trim().starts_with("type ") {
            preamble.push(line);
            continue;
        }
        if let Some(target) = manifest_target_file(line) {
            let normalized = target.replace('\\', "/");
            let mut placed = false;
            for (i, f) in apply_first.iter().enumerate() {
                if normalized == *f {
                    first_buckets[i].push(line);
                    placed = true;
                    break;
                }
            }
            if !placed {
                for (i, f) in apply_last.iter().enumerate() {
                    if normalized == *f {
                        last_buckets[i].push(line);
                        placed = true;
                        break;
                    }
                }
            }
            if !placed {
                middle.push(line);
            }
        } else {
            middle.push(line);
        }
    }

    let mut result: Vec<&str> = Vec::new();
    result.extend(&preamble);
    for bucket in &first_buckets {
        result.extend(bucket);
    }
    result.extend(&middle);
    for bucket in &last_buckets {
        result.extend(bucket);
    }

    let mut text = result.join("\n");
    if manifest.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// H1: insert `lines` right after the manifest's `type` line.
fn insert_after_type(manifest: &str, lines: &[String]) -> Result<String, String> {
    let all: Vec<&str> = manifest.lines().collect();
    let pos = all
        .iter()
        .position(|l| l.trim().starts_with("type "))
        .ok_or("updatev3.manifest has no `type` line to insert after")?;
    let mut result: Vec<&str> = Vec::with_capacity(all.len() + lines.len());
    result.extend_from_slice(&all[..=pos]);
    result.extend(lines.iter().map(String::as_str));
    result.extend_from_slice(&all[pos + 1..]);
    let mut text = result.join("\n");
    if manifest.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

fn insert_force_fail(manifest: &str, target_file: &str, after: bool) -> Result<String, String> {
    // J1: matched by Win32 identity (trailing spaces/dots ignored), so MX's
    // pair (`firefox.exe` and its alias `"firefox.exe "`) counts as one file:
    // before = ahead of the first line, after = behind the last.
    let normalized = logscan::win_ident(&target_file.replace('\\', "/")).to_string();
    let lines: Vec<&str> = manifest.lines().collect();
    let mut found_pos = None;

    for (i, line) in lines.iter().enumerate() {
        if let Some(target) = manifest_target_file(line) {
            if logscan::win_ident(&target.replace('\\', "/")) == normalized {
                found_pos = Some(i);
                if !after {
                    break;
                }
            }
        }
    }

    let pos = found_pos.ok_or_else(|| {
        let flag = if after { "--force-fail-after" } else { "--force-fail-before" };
        format!("{flag}: file '{target_file}' not found in manifest")
    })?;
    let pos = if after { pos + 1 } else { pos };

    let mut result: Vec<&str> = Vec::with_capacity(lines.len() + 1);
    result.extend_from_slice(&lines[..pos]);
    result.push("patch \"WILLFAIL.patch\" \"WILLFAIL\"");
    result.extend_from_slice(&lines[pos..]);

    let mut text = result.join("\n");
    if manifest.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "--cleanup" => {
                let root = std::env::current_dir()
                    .map_err(|e| format!("cwd: {e}"))?;
                println!("Cleaning up Firefox startup registrations under {} ...", root.display());
                updater::cleanup_firefox_registrations(&root);
                // SR-O22: and the harness's crash reports in the real pending\ (after any --crash-upload before it).
                for line in crash_report::contain_pending("--cleanup") {
                    println!("{line}");
                }
                println!("Done.");
                return Ok(None);
            }
            "--from" => cfg.from = next_val(&mut args, "--from")?,
            "--to" => cfg.to = next_val(&mut args, "--to")?,
            "--platform" => cfg.platform = next_val(&mut args, "--platform")?,
            "--delays" => {
                cfg.delays_ms = next_val(&mut args, "--delays")?
                    .split(',')
                    .map(|s| s.trim().parse::<u64>().map_err(|_| format!("bad delay: {s}")))
                    .collect::<Result<Vec<_>, _>>()?;
            }
            "--iterations" => {
                cfg.iterations = next_val(&mut args, "--iterations")?
                    .parse()
                    .map_err(|_| "bad --iterations".to_string())?;
            }
            "--no-callback" => cfg.callback = false,
            "--callback-profile" => {
                cfg.callback_profile = match next_val(&mut args, "--callback-profile")?.as_str() {
                    "separate" => updater::CallbackProfile::Separate,
                    "same" => updater::CallbackProfile::Same,
                    other => return Err(format!("bad --callback-profile: {other} (separate|same)")),
                };
            }
            "--verify" => cfg.verify = true,
            "--prepare-only" => cfg.prepare_only = true,
            "--scan-logs" => {
                while let Some(p) = args.next_if(|a| !a.starts_with("--")) {
                    cfg.scan_logs.push(PathBuf::from(p));
                }
                if cfg.scan_logs.is_empty() {
                    return Err("--scan-logs requires at least one path".to_string());
                }
            }
            "--classify" => cfg.classify = Some(PathBuf::from(next_val(&mut args, "--classify")?)),
            // Diagnostic (USAGE "DIAGNOSTIC OPTIONS"): session files of a profile / run, no prepare (SR-B1).
            "--session-report" => {
                cfg.session_report = Some(PathBuf::from(next_val(&mut args, "--session-report")?))
            }
            // Debugging (USAGE "DEBUGGING OPTIONS"): --mozlz4 decode|encode <IN> <OUT>,
            // --mozlz4 check <PATH>... (decode, parse, re-encode, decode, compare).
            "--mozlz4" => {
                let mode = next_val(&mut args, "--mozlz4")?;
                let mut paths = Vec::new();
                while let Some(p) = args.next_if(|a| !a.starts_with("--")) {
                    paths.push(PathBuf::from(p));
                }
                if paths.is_empty() {
                    return Err("--mozlz4 requires paths".to_string());
                }
                cfg.mozlz4 = Some((mode, paths));
            }
            // Debugging (USAGE "DEBUGGING OPTIONS", SR-O6): --update-lock-check [<INSTALL>...]:
            // the computed install hashes against the registry's TaskBarIDs, and each
            // path's update root.
            "--update-lock-check" => {
                let mut paths = Vec::new();
                while let Some(p) = args.next_if(|a| !a.starts_with("--")) {
                    paths.push(p);
                }
                cfg.update_lock_check = Some(paths);
            }
            // Debugging (USAGE "DEBUGGING OPTIONS", SR-O8): --stall-check <PATH>...:
            // the STALLED rule on every console-*.txt under PATH.
            "--stall-check" => {
                while let Some(p) = args.next_if(|a| !a.starts_with("--")) {
                    cfg.stall_check.push(PathBuf::from(p));
                }
                if cfg.stall_check.is_empty() {
                    return Err("--stall-check requires paths".to_string());
                }
            }
            // Diagnostic (USAGE "DIAGNOSTIC OPTIONS"): profile verdict of <run-dir>/ffprofile against <run-dir>/install.
            "--profile-status" => {
                cfg.profile_status = Some(PathBuf::from(next_val(&mut args, "--profile-status")?))
            }
            // Diagnostic (USAGE "DIAGNOSTIC OPTIONS"): relaunch <run-dir>/install on a copy of <run-dir>/ffprofile.
            "--relaunch" => cfg.relaunch = Some(PathBuf::from(next_val(&mut args, "--relaunch")?)),
            "--swap-test" => cfg.swap_test = true,
            "--session-launch" => {
                let v = next_val(&mut args, "--session-launch")?;
                let mut exits = Vec::new();
                for item in v.split(',').filter(|s| !s.is_empty()) {
                    let (mode, headless) = match item.strip_suffix("+headless") {
                        Some(m) => (m, true),
                        None => (item, false),
                    };
                    let exit = session_launch::SessionExit::parse(mode).map_err(|e| format!("--session-launch: {e}"))?;
                    if headless && exit.is_clean() {
                        return Err("--session-launch: clean+headless: a clean exit needs a window (WM_CLOSE)".to_string());
                    }
                    exits.push((exit, !headless));
                }
                if exits.is_empty() {
                    return Err("--session-launch requires at least one exit mode".to_string());
                }
                cfg.session_launch = Some(exits);
            }
            "--seed-session" => {
                let v = next_val(&mut args, "--seed-session")?;
                let n: usize = v.parse().map_err(|_| format!("bad --seed-session {v:?}"))?;
                if n == 0 {
                    return Err("--seed-session: at least 1 URL".to_string());
                }
                cfg.seed_session = Some(n);
            }
            "--seed-from" => cfg.seed_from = Some(PathBuf::from(next_val(&mut args, "--seed-from")?)),
            "--startup-page" => {
                let v = next_val(&mut args, "--startup-page")?;
                let page: i64 = v.parse().map_err(|_| format!("bad --startup-page {v:?}"))?;
                if !(0..=3).contains(&page) {
                    return Err(format!("--startup-page {page}: 0 (blank), 1 (home), 2 (last page visited, legacy) or 3 (restore)"));
                }
                cfg.startup_page = Some(page);
            }
            "--resume-session-once" => cfg.resume_session_once = true,
            "--seed-exit" => {
                let v = next_val(&mut args, "--seed-exit")?;
                cfg.seed_exit = Some(match v.as_str() {
                    "clean" => session_launch::SessionExit::Clean,
                    "kill" => session_launch::SessionExit::KillAfterWrite,
                    _ => return Err(format!("--seed-exit {v:?}: clean or kill")),
                });
            }
            "--mix" => {
                let v = next_val(&mut args, "--mix")?;
                let files: Vec<String> = v.split(',').map(str::trim).filter(|f| !f.is_empty()).map(str::to_string).collect();
                if files.is_empty() {
                    return Err("--mix requires at least one file (or `binaries`)".to_string());
                }
                cfg.mix = Some(files);
            }
            "--session-seq" => {
                let v = next_val(&mut args, "--session-seq")?;
                cfg.session_seq = Some(session_seq::SeqStep::parse_list(&v).map_err(|e| format!("--session-seq: {e}"))?);
            }
            "--session-relaunch" => {
                let v = next_val(&mut args, "--session-relaunch")?;
                cfg.session_relaunch =
                    Some(session_sweep::RelaunchKind::parse_list(&v).map_err(|e| format!("--session-relaunch: {e}"))?);
            }
            "--session-relaunch-purge" => cfg.session_relaunch_purge = true,
            "--session-urls" => {
                let v = next_val(&mut args, "--session-urls")?;
                cfg.session_urls = v.parse().map_err(|_| format!("bad --session-urls {v:?}"))?;
            }
            "--marker-port" => {
                let v = next_val(&mut args, "--marker-port")?;
                let port: u16 = v.parse().map_err(|_| format!("bad --marker-port {v:?}"))?;
                if port == 0 {
                    return Err("--marker-port: 0 is the default (an ephemeral port); give a fixed port".to_string());
                }
                cfg.marker_port = Some(port);
            }
            "--relaunch-check" => cfg.relaunch_check = true,
            "--drop-window-geometry" => session_launch::set_drop_window_geometry(),
            "--glean-upload" => updater::set_glean_upload(),
            "--crash-upload" => crash_report::set_crash_upload(),
            "--seed-pad" => {
                let v = next_val(&mut args, "--seed-pad")?;
                session_seq::set_seed_pad(session_seq::SeedPad::parse(&v)?);
                cfg.seed_pad = true;
            }
            "--relaunch-visible" => cfg.relaunch_visible = true,
            "--relaunch-click" => {
                let v = next_val(&mut args, "--relaunch-click")?;
                cfg.relaunch_click = Some(uia::ClickSpec::parse(&v).map_err(|e| format!("--relaunch-click: {e}"))?);
            }
            "--callback-remote" => cfg.callback_remote = true,
            "--callback-visible" => cfg.callback_visible = true,
            "--callback-exit" => {
                let v = next_val(&mut args, "--callback-exit")?;
                cfg.callback_exit =
                    Some(session_launch::SessionExit::parse(&v).map_err(|e| format!("--callback-exit: {e}"))?);
            }
            "--split-dirty" => cfg.split_dirty = true,
            "--lock-test" => cfg.lock_test = true,
            "--interrupt-test" => cfg.interrupt_test = true,
            "--complete-update" => cfg.complete_update = true,
            "--simulate-removefile" => cfg.simulate_removefile = true,
            "--tc-partial" => cfg.tc_partial = true,
            "--windbgx" => cfg.windbgx = true,
            "--custom-updater" => cfg.custom_updater = Some(PathBuf::from(next_val(&mut args, "--custom-updater")?)),
            "--apply-first" => {
                cfg.apply_first = next_val(&mut args, "--apply-first")?
                    .split(',')
                    .map(|s| s.trim().replace('\\', "/"))
                    .collect();
            }
            "--apply-last" => {
                cfg.apply_last = next_val(&mut args, "--apply-last")?
                    .split(',')
                    .map(|s| s.trim().replace('\\', "/"))
                    .collect();
            }
            "--force-fail-before" => {
                cfg.force_fail_before = Some(
                    next_val(&mut args, "--force-fail-before")?.replace('\\', "/"),
                );
            }
            "--force-fail-after" => {
                cfg.force_fail_after = Some(
                    next_val(&mut args, "--force-fail-after")?.replace('\\', "/"),
                );
            }
            "--manifest-insert-after-type" => {
                cfg.manifest_insert.push(next_val(&mut args, "--manifest-insert-after-type")?.trim().to_string())
            }
            "--manifest-file" => cfg.manifest_file = Some(PathBuf::from(next_val(&mut args, "--manifest-file")?)),
            "--manifest-variant" => {
                let v = next_val(&mut args, "--manifest-variant")?;
                cfg.manifest_variant = Some(ManifestVariant::parse(&v).ok_or_else(|| {
                    format!("--manifest-variant: unknown variant {v:?} (MR1, MRA, MG, MC, MCL, MX, MXC or MXCK)")
                })?);
            }
            "--custom-updater-inplace" => cfg.custom_updater_inplace = true,
            "--expect-signature-failure" => cfg.expect_signature_failure = true,
            "--launch-during" => {
                cfg.launch_during = Some(
                    next_val(&mut args, "--launch-during")?.replace('\\', "/"),
                );
            }
            "--hold" => cfg.hold = Some(next_val(&mut args, "--hold")?.replace('\\', "/")),
            "--hold-draft" => cfg.hold_draft = true,
            "--stale-backup" | "--stale-alias-backup" => {
                let v = next_val(&mut args, &arg)?;
                let (file, src) = match v.split_once('=') {
                    Some((f, s)) => (f, Some(PathBuf::from(s))),
                    None => (v.as_str(), None),
                };
                let file = file.trim().replace('\\', "/");
                // J1: L = `FILE .moz-backup`, the alias slot `"FILE "`'s backup.
                let file = if arg == "--stale-alias-backup" { format!("{file} ") } else { file };
                cfg.stale_backups.push((file, src));
            }
            "--from-precomplete-no-exe" => cfg.from_precomplete_no_exe = true,
            "--block-draft" => cfg.block_draft = Some(next_val(&mut args, "--block-draft")?.replace('\\', "/")),
            "--corrupt-source" => cfg.corrupt_sources.push(next_val(&mut args, "--corrupt-source")?.replace('\\', "/")),
            "--kill-at-discard" => {
                cfg.kill_at_discard = Some(next_val(&mut args, "--kill-at-discard")?.replace('\\', "/"))
            }
            "--chain" => {
                cfg.chain = Some(match next_val(&mut args, "--chain")?.as_str() {
                    "same" => ChainMode::Same,
                    "complete" => ChainMode::Complete,
                    other => {
                        return Err(format!(
                            "bad --chain: {other} (same|complete; for a next-version partial use --chain-mar <to>-<to2>)"
                        ))
                    }
                });
            }
            "--chain-mar" => {
                let v = next_val(&mut args, "--chain-mar")?;
                // Versions contain no `-`: split at the only one.
                let (to, to2) = v
                    .split_once('-')
                    .filter(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('-'))
                    .ok_or_else(|| format!("bad --chain-mar: {v} (expected <to>-<to2>, e.g. 157.0b1-157.0b2)"))?;
                cfg.chain_mar_from = Some(to.to_string());
                cfg.chain = Some(ChainMode::Next(to2.to_string()));
            }
            "--chain-next" if args.peek().is_some_and(|v| v == "same") => {
                args.next();
                cfg.chain_next = Some("same".to_string());
                cfg.chain_next_from = None;
            }
            "--chain-next" => {
                let v = next_val(&mut args, "--chain-next")?;
                let (to, to2) = v
                    .split_once('-')
                    .filter(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('-'))
                    .ok_or_else(|| format!("bad --chain-next: {v} (expected <to>-<to2>, e.g. 157.0b1-157.0b2)"))?;
                cfg.chain_next_from = Some(to.to_string());
                cfg.chain_next = Some(to2.to_string());
            }
            "--chain-next-custom-updater" => {
                cfg.chain_next_custom_updater = Some(PathBuf::from(next_val(&mut args, "--chain-next-custom-updater")?))
            }
            "--chain-kill-at-discard" => {
                cfg.chain_kill_at_discard = Some(next_val(&mut args, "--chain-kill-at-discard")?.replace('\\', "/"))
            }
            "--chain-custom-updater" => {
                cfg.chain_custom_updater = Some(PathBuf::from(next_val(&mut args, "--chain-custom-updater")?))
            }
            "--chain-manifest-variant" => {
                let v = next_val(&mut args, "--chain-manifest-variant")?;
                if v.eq_ignore_ascii_case("genuine") {
                    cfg.chain_genuine = true;
                } else {
                    cfg.chain_manifest_variant = Some(ManifestVariant::parse(&v).ok_or_else(|| {
                        format!("bad --chain-manifest-variant: {v} (MR1|MRA|MG|MC|MCL|MX|MXC|genuine)")
                    })?);
                }
            }
            // Diagnostic (USAGE "DIAGNOSTIC OPTIONS"): do not launch the stray firefox.exe (updater + --hold only).
            "--no-stray" => cfg.no_stray = true,
            "--tag" => {
                let t = next_val(&mut args, "--tag")?;
                if t.is_empty() || !t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
                    return Err(format!("bad --tag {t:?}: use letters, digits, '.', '_', '-'"));
                }
                cfg.tag = Some(t);
            }
            "--staged" => cfg.staged = true,
            "--pause-at" => {
                let v = next_val(&mut args, "--pause-at")?.replace('\\', "/");
                cfg.pause_at = Some(if v == "new-binaries" {
                    updater::PauseAt::NewBinaries
                } else if let Some(f) = v.strip_prefix("commit:") {
                    updater::PauseAt::Commit(f.to_string())
                } else {
                    updater::PauseAt::File(v)
                });
            }
            "--probe-open" => cfg.probe_open = Some(next_val(&mut args, "--probe-open")?.replace('\\', "/")),
            "--hold-at-trigger" => {
                cfg.hold_at_trigger = Some(next_val(&mut args, "--hold-at-trigger")?.replace('\\', "/"))
            }
            "--stray-before" => cfg.stray_before = true,
            "--scanner" => {
                let v = next_val(&mut args, "--scanner")?;
                cfg.scanner = Some(v.parse().map_err(|_| format!("bad --scanner: {v} (milliseconds)"))?);
            }
            "--install-root" => cfg.install_root = Some(PathBuf::from(next_val(&mut args, "--install-root")?)),
            "--fill-to" => cfg.fill_to = Some(next_val(&mut args, "--fill-to")?.replace('\\', "/")),
            "--trim" => cfg.trim = true,
            "--min-free" => {
                let v = next_val(&mut args, "--min-free")?;
                cfg.min_free = parse_signed_bytes(&v)
                    .and_then(|n| u64::try_from(n).ok())
                    .ok_or_else(|| format!("bad --min-free: {v} (bytes, K/M/G suffix)"))?;
            }
            "--profile-root" => cfg.profile_root = Some(PathBuf::from(next_val(&mut args, "--profile-root")?)),
            "--fill-profile" => {
                let v = next_val(&mut args, "--fill-profile")?;
                cfg.fill_profile = Some(profile_root::FillProfile::parse(&v, parse_signed_bytes)?);
            }
            "--fill-slack" => {
                let v = next_val(&mut args, "--fill-slack")?;
                cfg.fill_slack = parse_signed_bytes(&v).ok_or_else(|| format!("bad --fill-slack: {v} (signed bytes, K/M suffix)"))?;
            }
            "--scanner-retry" => {
                let v = next_val(&mut args, "--scanner-retry")?;
                cfg.scanner_retry = v.parse().map_err(|_| format!("bad --scanner-retry: {v} (milliseconds)"))?;
            }
            "--scanner-share" => {
                let v = next_val(&mut args, "--scanner-share")?;
                cfg.scanner_share =
                    scanner::Share::parse(&v).ok_or_else(|| format!("bad --scanner-share: {v} (read|rw|rwd)"))?;
            }
            "--stray-exit" => {
                cfg.stray_exit = Some(match next_val(&mut args, "--stray-exit")?.as_str() {
                    "kill" => updater::StrayExit::Kill,
                    "keep" => updater::StrayExit::Keep,
                    "kill-after-write" => updater::StrayExit::KillAfterWrite,
                    "close" => updater::StrayExit::Close,
                    other => return Err(format!("bad --stray-exit: {other} (kill|keep|kill-after-write|close)")),
                });
            }
            "--stray-visible" => cfg.stray_visible = true,
            "--stray-write-any" => cfg.stray_write_any = true,
            "--startup-crashes" => {
                let v = next_val(&mut args, "--startup-crashes")?;
                cfg.startup_crashes =
                    Some(v.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| format!("bad --startup-crashes: {v} (a count >= 0)"))?);
            }
            "--nightly" => cfg.nightly = true,
            "--version" => cfg.version = Some(next_val(&mut args, "--version")?),
            "--from-version" => cfg.from_version = Some(next_val(&mut args, "--from-version")?),
            "--to-version" => cfg.to_version = Some(next_val(&mut args, "--to-version")?),
            "--candidates" => {
                cfg.candidates = Some(
                    next_val(&mut args, "--candidates")?
                        .parse()
                        .map_err(|_| "bad --candidates (expected a build number, e.g. 1)".to_string())?,
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(cfg))
}

/// O27 `--trim`: delete `install\` (and `install.bak\`) from a snapshot and
/// empty its top-level `*profile` directories but for `compatibility.ini`.
/// `keep_session` (SR-D1, `--seed-session`): the `ffprofile-*` copies are
/// trimmed too, and every profile keeps its session files (`sessionstore.jsonlz4`,
/// `sessionstore-backups\`), `prefs.js`, `Invalidprefs.js` and
/// `sessionCheckpoints.json`. Returns the report line.
fn trim_snapshot(snapshot: &Path, keep_session: bool) -> String {
    const SESSION_KEEP: [&str; 5] =
        ["sessionstore.jsonlz4", "sessionstore-backups", "prefs.js", "Invalidprefs.js", "sessionCheckpoints.json"];
    fn size_of(p: &Path) -> u64 {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => std::fs::read_dir(p)
                .map(|rd| rd.flatten().map(|e| size_of(&e.path())).sum())
                .unwrap_or(0),
            Ok(m) => m.len(),
            Err(_) => 0,
        }
    }
    let mut removed: Vec<String> = Vec::new();
    let mut warnings = String::new();
    let mut freed = 0u64;
    let mut remove = |p: &Path, warnings: &mut String| -> bool {
        let sz = size_of(p);
        let res = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        match res {
            Ok(()) => {
                freed += sz;
                true
            }
            Err(e) => {
                warnings.push_str(&format!("  warning: --trim: could not remove {}: {e}\n", p.display()));
                false
            }
        }
    };
    for d in ["install", "install.bak"] {
        let p = snapshot.join(d);
        if p.exists() && remove(&p, &mut warnings) {
            removed.push(format!("{d}\\"));
        }
    }
    let mut profiles: Vec<PathBuf> = std::fs::read_dir(snapshot)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    e.path().is_dir() && (name.ends_with("profile") || (keep_session && name.starts_with("ffprofile-")))
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    profiles.sort();
    for prof in profiles {
        let name = prof.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let entries: Vec<PathBuf> = std::fs::read_dir(&prof)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        !name.eq_ignore_ascii_case("compatibility.ini")
                            && !(keep_session && SESSION_KEEP.iter().any(|k| name.eq_ignore_ascii_case(k)))
                    })
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        if entries.is_empty() {
            continue;
        }
        let mut n = 0;
        for e in &entries {
            if remove(e, &mut warnings) {
                n += 1;
            }
        }
        if n > 0 {
            removed.push(format!(
                "{name}\\ (all but compatibility.ini{})",
                if keep_session { " and the session files, prefs.js, sessionCheckpoints.json" } else { "" }
            ));
        }
    }
    if removed.is_empty() {
        return format!("{warnings}  trim: nothing to remove\n");
    }
    format!("{warnings}  trim: removed {} ({})\n", removed.join(", "), updater::mb(freed))
}

/// `--fill-slack` / `--min-free`: a signed byte count with an optional K/M/G
/// suffix (1024-based).
fn parse_signed_bytes(v: &str) -> Option<i64> {
    let (neg, body) = match v.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    };
    let (num, mult) = match body.chars().last()?.to_ascii_uppercase() {
        'K' => (&body[..body.len() - 1], 1024),
        'M' => (&body[..body.len() - 1], 1024 * 1024),
        'G' => (&body[..body.len() - 1], 1024 * 1024 * 1024),
        _ => (body, 1),
    };
    let n: i64 = num.parse().ok()?;
    let n = n.checked_mul(mult)?;
    Some(if neg { -n } else { n })
}

/// O10: `name` prefixed with `--tag` (`<tag>-<name>`), or unchanged without it.
fn tagged(cfg: &Config, name: &str) -> String {
    match &cfg.tag {
        Some(t) => format!("{t}-{name}"),
        None => name.to_string(),
    }
}

fn next_val(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} requires a value"))
}

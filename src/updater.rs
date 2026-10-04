//! Stage a partial MAR and drive `updater.exe` while launching `firefox.exe`
//! mid-update. The updater is invoked non-staged, in-place, optionally with
//! a callback to `firefox.exe` (`--callback`), so it races the filesystem
//! against the browser launched mid-update.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::manifest::{Manifest, TreeReport};
use crate::profile::{ExpectedStamps, ProfileReport, Stamp};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TreeState {
    /// Every file at the TO version, backups gone.
    Updated,
    /// Every file at the FROM version.
    RollbackOk,
    /// Uniformly TO, but `.moz-backup`/`tobedeleted\` residue remains.
    UpdatedDirty,
    /// Mixed versions and/or truncated files.
    Damaged,
}

/// `--seed-session` in the sweep (SR-D1): called with (`install\`,
/// `ffprofile/`) once the tree is staged, before the updater starts.
pub type SeedHook<'a> = &'a dyn Fn(&Path, &Path) -> Result<(), String>;

pub struct Outcome {
    pub tree_state: TreeState,
    pub status: String,
    pub exit: i32,
    pub report: TreeReport,
    pub backups: Vec<String>,
    /// `.moz-draft` files left in the install (J1: listed as residue, e.g. MX's
    /// `firefox.exe .moz-draft`; they do not change the tree state).
    pub drafts: Vec<String>,
    pub tobedeleted: bool,
    /// `UpdatedDirty` whose only residue is the running `updater.exe`, moved
    /// to `tobedeleted\` (no `.moz-backup` left). Reported apart with `--split-dirty`.
    pub dirt_only_updater: bool,
    pub phase_at_launch: String,
    pub crashreporter_found: bool,
    /// Downgrade verdict for `run_dir/ffprofile` against the resulting tree.
    pub profile: ProfileReport,
    /// Last update.log line when `ffprofile/compatibility.ini` first appeared.
    pub phase_at_stamp: Option<String>,
    /// Milliseconds from the stray's launch to that first appearance.
    pub stamp_elapsed_ms: Option<u64>,
    /// `--relaunch-check`: the tree relaunched on `ffprofile/` (AHEAD attempts only).
    pub relaunch: Option<Relaunch>,
    /// `--relaunch-check`: `--allow-downgrade` on a profile copy, after a LOCKOUT.
    pub relaunch_control: Option<Relaunch>,
    /// `--hold <FILE>`: the install file held open while the updater ran.
    pub hold: Option<String>,
    /// `--pause-at`: what happened while the updater was suspended.
    pub pause: Option<PauseInfo>,
    /// `--stale-backup` / `--block-draft`: failure phase and planted-backup fates.
    pub injections: Option<InjectionReport>,
    /// G2: the stale-backup restore signature scan of this attempt's update.log.
    pub log_scan: crate::logscan::LogScan,
    /// `--kill-at-discard`: where the updater was killed and what it left.
    pub kill: Option<KillInfo>,
    /// `--staged` (G10): the staging step and the replace request.
    pub staged: Option<StagedInfo>,
    /// `--stray-before` (G12): the stray started before the updater.
    pub stray_before: Option<StrayBeforeInfo>,
    /// `--scanner <ms>` (G15): the security-software-like scanner's opens.
    pub scanner: Option<crate::scanner::ScannerInfo>,
    /// `--callback-profile same` (G16, O3): what the updater's callback did.
    pub callback: Option<CallbackInfo>,
    /// `--fill-to FILE` (I1): the space budget and the filler created.
    pub fill: Option<FillInfo>,
    /// O11: the natural-race stray's spawn result and early exit (`None`
    /// on the paths that launch no stray this way: pause, --no-stray, ...).
    pub stray: Option<StrayInfo>,
}

/// `--staged` (G10): a staged update as Firefox runs it on Windows
/// (`ApplyUpdate` in `toolkit/xre/nsUpdateDriver.cpp`): first the staging
/// call (`<install>\updater.exe 3 <patch> <install> <install>\updated first -1`,
/// no callback: the updater copies the install to `updated\` and applies the
/// MAR there, writing `applied`), then, on the next startup, the replace
/// request (`... first <pid>/replace <cwd> <firefox.exe> [args]`: `install` ->
/// `install.bak`, `install.bak\updated` -> `install`, `install.bak` deleted).
pub struct StagedInfo {
    pub stage_cmd: String,
    pub stage_exit: i32,
    pub stage_status: String,
    pub stage_ms: u64,
    /// Verdict on `install\updated\` right after staging (content vs TO).
    pub staged_verdict: String,
    /// Files at TO / at FROM / matching neither / missing in `updated\`.
    pub staged_counts: Option<(usize, usize, usize, usize)>,
    /// Non-TO files of `updated\` (stale, corrupt, missing), for the report.
    pub staged_off: Vec<String>,
    /// `.moz-backup` / `.moz-draft` files in `updated\` after staging.
    pub staged_backups: Vec<String>,
    pub staged_drafts: Vec<String>,
    /// The replace request: (command, exit, update.status, ms). `None` = not
    /// run (staging did not write `applied`).
    pub replace: Option<(String, i32, String, u64)>,
    /// After the replace: `install.bak` (the old install) still present, and
    /// `install\updated\` still present.
    pub bak_left: bool,
    pub updated_left: bool,
    /// Last `update.log` line of the replace request.
    pub replace_last_log: Option<String>,
}

impl StagedInfo {
    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "staging: exit={} status={} ({} ms)\n  cmd: {}\n",
            self.stage_exit, self.stage_status, self.stage_ms, self.stage_cmd
        ));
        s.push_str(&format!("staged tree (install\\updated\\ after staging): {}", self.staged_verdict));
        if let Some((to, from, neither, missing)) = self.staged_counts {
            s.push_str(&format!(" ({to} at TO or unchanged, {from} at FROM, {neither} matching neither, {missing} missing)"));
        }
        s.push('\n');
        for f in &self.staged_off {
            s.push_str(&format!("  staged NOT-TO : {f}\n"));
        }
        for f in &self.staged_backups {
            s.push_str(&format!("  staged BACKUP : updated\\{f}\n"));
        }
        for f in &self.staged_drafts {
            s.push_str(&format!("  staged DRAFT  : updated\\{f}\n"));
        }
        match &self.replace {
            None => s.push_str("replace request: not run (staging did not write `applied`)\n"),
            Some((cmd, exit, status, ms)) => {
                s.push_str(&format!("replace request: exit={exit} status={status} ({ms} ms)\n  cmd: {cmd}\n"));
                if let Some(l) = &self.replace_last_log {
                    s.push_str(&format!("  last update.log line: {l}\n"));
                }
                s.push_str(&format!(
                    "  after the swap: install.bak {}, install\\updated\\ {}\n",
                    if self.bak_left { "LEFT" } else { "removed" },
                    if self.updated_left { "LEFT" } else { "absent" }
                ));
            }
        }
        s
    }
}

/// `--stale-backup FILE[=SRC]`: a `FILE.moz-backup` planted after staging and
/// before the updater starts (a leftover from an older failed update).
pub struct StaleBackup {
    /// Install-relative, `/`-separated.
    pub file: String,
    /// Where the planted content comes from (SRC, or FROM + marker).
    pub source: String,
    pub bytes: Vec<u8>,
    pub hash: crate::manifest::FileHash,
}

/// Marker appended to FILE's FROM content by `--stale-backup FILE` (no SRC),
/// so the planted content matches neither reference.
pub const STALE_BACKUP_MARKER: &[u8] = b"\r\n[bug1681745-repro --stale-backup marker]\r\n";

/// `--corrupt-source FILE`: one byte of the installed `patch` target FILE
/// flipped after staging, so the updater's source check (`LoadSourceFile`:
/// size OK, CRC mismatch -> `CRC_ERROR`) fails: in DRAFT for post-fix
/// updaters, in EXECUTE (before FILE's backup) for pre-fix ones.
pub struct CorruptSource {
    /// Install-relative, `/`-separated.
    pub file: String,
    pub offset: u64,
    /// The byte written at `offset` (FROM's byte XOR 0xFF).
    pub byte: u8,
    /// Hash of FILE's FROM content with that byte flipped.
    pub hash: crate::manifest::FileHash,
}

/// `--stale-backup`, `--block-draft` and `--corrupt-source` for one attempt.
pub struct Injections<'a> {
    pub stale_backups: &'a [StaleBackup],
    /// `--block-draft FILE`: a pre-existing `FILE.moz-draft` held without
    /// `FILE_SHARE_DELETE`, so the post-fix updater's `draft_discard` fails in DRAFT.
    pub block_draft: Option<&'a str>,
    pub corrupt_sources: &'a [CorruptSource],
    /// `--fill-to FILE` (I1): the filler created after staging (not a failure
    /// trigger of its own for `InjectionReport`).
    pub fill: Option<&'a FillSpec>,
}

impl Injections<'_> {
    fn active(&self) -> bool {
        !self.stale_backups.is_empty() || self.block_draft.is_some() || !self.corrupt_sources.is_empty()
    }

    /// (manifest key, hash) of every `--corrupt-source` content, for
    /// `TreeReport::mark_injected`.
    pub fn injected_hashes(&self) -> Vec<(String, crate::manifest::FileHash)> {
        self.corrupt_sources.iter().map(|c| (c.file.replace('/', "\\"), c.hash.clone())).collect()
    }
}

/// What became of a planted `FILE.moz-backup` after the updater exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupFate {
    /// FILE now has the planted content and `FILE.moz-backup` is gone.
    Restored,
    /// `FILE.moz-backup` is gone and FILE is not the planted content.
    Discarded,
    /// `FILE.moz-backup` is still there, with the planted content.
    Left,
    /// A `FILE.moz-backup` is there but with other content (O19, J1): the
    /// planted one was replaced (or restored) and the name now holds another
    /// backup, e.g. this run's own backup of FILE.
    Replaced,
}

impl BackupFate {
    pub fn label(self) -> &'static str {
        match self {
            BackupFate::Restored => "restored",
            BackupFate::Discarded => "discarded",
            BackupFate::Left => "left",
            BackupFate::Replaced => "replaced (the name holds another file, e.g. this run's own backup)",
        }
    }
}

/// Per-attempt `--stale-backup` / `--block-draft` result.
pub struct InjectionReport {
    /// Last `DRAFT`/`EXECUTE` line before `### draft failed` / `### execution
    /// failed`, with that marker (`None` = no such marker in update.log).
    pub failure_phase: Option<String>,
    pub draft_lines: usize,
    pub execute_lines: usize,
    pub block_draft: Option<String>,
    /// (FILE, source, planted sha256 hex, fate).
    pub stale: Vec<(String, String, String, BackupFate)>,
    /// `--corrupt-source`: (FILE, flipped offset, injected sha256 hex, what FILE is now).
    pub corrupt: Vec<(String, u64, String, &'static str)>,
}

impl InjectionReport {
    /// Multi-line summary (each line newline-terminated), for the report and `stale-backup.txt`.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let phase = self.failure_phase.as_deref().unwrap_or("none (no `### draft failed` / `### execution failed` in update.log)");
        s.push_str(&format!(
            "failure phase: {phase}; update.log has {} DRAFT and {} EXECUTE lines\n",
            self.draft_lines, self.execute_lines
        ));
        if let Some(f) = &self.block_draft {
            s.push_str(&format!("block-draft: {f}.moz-draft planted and held without FILE_SHARE_DELETE until updater exit\n"));
            if self.draft_lines == 0 {
                s.push_str("WARNING: update.log has no DRAFT line: this updater has no DRAFT phase (pre-fix, < 156), so --block-draft had no effect\n");
            }
        }
        for (file, source, hex, fate) in &self.stale {
            // J1: quoted when the name has a space (L, `firefox.exe .moz-backup`).
            let name = format!("{file}.moz-backup");
            let name = if name.contains(' ') { format!("{name:?}") } else { name };
            s.push_str(&format!("stale-backup {name} ({source}, sha256 {hex}): {}\n", fate.label()));
        }
        for (file, offset, hex, now) in &self.corrupt {
            s.push_str(&format!(
                "corrupt-source {file}: byte at offset {offset} flipped before the updater started (sha256 {hex}); now: {now}\n"
            ));
        }
        s
    }
}

use crate::logscan::log_msg;

/// `--stale-backup` / `--block-draft` report, read after the updater exited.
fn injection_report(
    install_dir: &Path,
    update_log: &Path,
    inj: &Injections,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
) -> InjectionReport {
    let log = fs::read_to_string(update_log).unwrap_or_default();
    let msgs: Vec<&str> = log.lines().map(log_msg).collect();
    let is_step = |m: &&&str| m.starts_with("DRAFT ") || m.starts_with("EXECUTE ");
    let failure_phase = msgs
        .iter()
        .position(|m| m.starts_with("### draft failed") || m.starts_with("### execution failed"))
        .map(|i| {
            let last = msgs[..i].iter().rev().find(is_step).copied().unwrap_or("<no DRAFT/EXECUTE line before it>");
            format!("{last} ({})", msgs[i])
        });
    let stale = inj
        .stale_backups
        .iter()
        .map(|sb| {
            // J1: the backup is named as written (`firefox.exe .moz-backup` for
            // L), the file it restores to by its Win32 identity (`firefox.exe`).
            let backup = install_dir.join(format!("{}.moz-backup", sb.file.replace('/', "\\")));
            let path = install_dir.join(crate::logscan::win_ident(&sb.file).replace('/', "\\"));
            let fate = if backup.exists() {
                // O19: compare contents, the name may now hold this run's own backup.
                match crate::manifest::hash_file(&backup) {
                    Ok(h) if h != sb.hash => BackupFate::Replaced,
                    _ => BackupFate::Left,
                }
            } else if crate::manifest::hash_file(&path).ok().as_ref() == Some(&sb.hash) {
                BackupFate::Restored
            } else {
                BackupFate::Discarded
            };
            (sb.file.clone(), sb.source.clone(), crate::manifest::bytes_to_hex(&sb.hash.sha256), fate)
        })
        .collect();
    let corrupt = inj
        .corrupt_sources
        .iter()
        .map(|c| {
            let key = c.file.replace('/', "\\");
            let now = match crate::manifest::hash_file(&install_dir.join(&key)) {
                Err(_) => "missing",
                Ok(h) if h == c.hash => "injected (flipped byte still there, judged at-FROM)",
                Ok(h) if to_manifest.files.get(&key) == Some(&h) => "at TO",
                Ok(h) if from_manifest.files.get(&key) == Some(&h) => "at FROM (flip undone)",
                Ok(_) => "matches neither FROM, TO nor the injected content",
            };
            (c.file.clone(), c.offset, crate::manifest::bytes_to_hex(&c.hash.sha256), now)
        })
        .collect();
    InjectionReport {
        failure_phase,
        draft_lines: msgs.iter().filter(|m| m.starts_with("DRAFT ")).count(),
        execute_lines: msgs.iter().filter(|m| m.starts_with("EXECUTE ")).count(),
        block_draft: inj.block_draft.map(str::to_string),
        stale,
        corrupt,
    }
}

/// `--pause-at` trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PauseAt {
    /// `firefox.exe` and `xul.dll` on disk both have the TO size.
    NewBinaries,
    /// `FILE.moz-backup` exists and FILE exists (the `--launch-during` trigger).
    File(String),
    /// `commit:FILE` (post-fix updaters): the updater is blocked inside FILE's
    /// EXECUTE commit (the `FILE.moz-draft` -> FILE rename) by an oplock on the
    /// draft, armed once the DRAFT phase is over.
    Commit(String),
}

impl PauseAt {
    pub fn label(&self) -> &str {
        match self {
            PauseAt::NewBinaries => "new-binaries",
            PauseAt::File(f) => f,
            PauseAt::Commit(f) => f,
        }
    }
}

/// `--stray-exit`: what happens to the stray before the updater is resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrayExit {
    Kill,
    Keep,
    /// SR-D2: kept until its first `recovery.jsonlz4` write, then killed.
    KillAfterWrite,
    /// SR-D2 (`--stray-visible`): `WM_CLOSE` after that write, exit awaited.
    Close,
}

impl StrayExit {
    pub fn label(self) -> &'static str {
        match self {
            StrayExit::Kill => "kill",
            StrayExit::Keep => "keep",
            StrayExit::KillAfterWrite => "kill-after-write",
            StrayExit::Close => "close",
        }
    }

    /// The SR-D2 exits (`stray_session::end_stray`).
    pub fn session_end(self) -> Option<crate::stray_session::StrayEnd> {
        match self {
            StrayExit::KillAfterWrite => Some(crate::stray_session::StrayEnd::KillAfterWrite),
            StrayExit::Close => Some(crate::stray_session::StrayEnd::Close),
            StrayExit::Kill | StrayExit::Keep => None,
        }
    }
}

/// `--pause-at` + `--stray-exit` for one attempt.
pub struct PauseSpec {
    pub at: PauseAt,
    pub stray_exit: StrayExit,
    /// `--hold-draft` (with `commit:FILE` only): on resume, keep the draft's
    /// no-share-delete handle open, so FILE's commit fails (rollback).
    pub hold_draft: bool,
    /// `--probe-open FILE` (G12): at the pause, instead of launching a stray,
    /// try a `GENERIC_READ` open with full sharing on `install/FILE`.
    pub probe_open: Option<String>,
    /// `--hold-at-trigger FILE` (G12): at the pause, instead of launching a
    /// stray, open `install/FILE` without `FILE_SHARE_DELETE` and hold it
    /// until the updater exits.
    pub hold_at_trigger: Option<String>,
    /// `--no-stray` with `commit:FILE --hold-draft` (H4-run): the pause is a
    /// pure EXECUTE-failure injection, no stray is launched.
    pub no_stray: bool,
    /// `--stray-visible` (SR-D2): the stray without `--headless`.
    pub stray_visible: bool,
}

impl PauseSpec {
    /// A stray is launched at the pause unless a G12 action replaces it or
    /// `--no-stray` is given (`commit:FILE --hold-draft` only).
    pub fn launches_stray(&self) -> bool {
        !self.no_stray && self.probe_open.is_none() && self.hold_at_trigger.is_none()
    }
}

/// Per-attempt record of a `--pause-at` attempt.
pub struct PauseInfo {
    pub at: String,
    pub stray_exit: StrayExit,
    /// Milliseconds from updater start to the trigger (`None` = not reached).
    pub trigger_ms: Option<u64>,
    /// `new-binaries`: 20 ms resume/re-suspend rounds before the hashes matched TO.
    pub hash_retries: Option<u32>,
    /// `new-binaries`: `firefox.exe` and `xul.dll` hashes matched TO while suspended.
    pub hash_confirmed: bool,
    /// Stamp read from `ffprofile/compatibility.ini` while the updater was suspended.
    pub stamp: Option<Stamp>,
    /// Milliseconds from the stray's launch to that stamp.
    pub stamp_ms: Option<u64>,
    /// Exit code of a stray that exited on its own while the updater was suspended.
    pub stray_exited: Option<i32>,
    /// Stray still running when the updater was resumed.
    pub stray_alive_at_resume: bool,
    /// How long the updater stayed suspended (stray phase only).
    pub suspended_ms: u64,
    /// `commit:FILE`: how the blocked commit was released (`None` = not reached).
    pub commit_release: Option<String>,
    /// A stray is launched at the pause (false with `--probe-open` /
    /// `--hold-at-trigger`, which replace it).
    pub stray_mode: bool,
    /// `--probe-open FILE`: (FILE, result) of the open tried while suspended.
    pub probe: Option<(String, String)>,
    /// `--hold-at-trigger FILE`: (FILE, result) of the open taken while suspended.
    pub hold_at_trigger: Option<(String, String)>,
    /// H6-run (M19): the stray could not be started (e.g. `firefox.exe`
    /// absent: a complete MAR's precomplete `REMOVEFILE firefox.exe` moved it
    /// to its backup and its `add` has not been committed yet).
    pub stray_start_error: Option<String>,
    /// `--stray-visible` (SR-D2).
    pub stray_visible: bool,
    /// `--stray-exit kill-after-write|close` (SR-D2): the stray's session.
    pub stray_session: Option<crate::stray_session::StraySession>,
}

impl PauseInfo {
    /// One-line summary for the per-attempt report.
    pub fn render(&self) -> String {
        let trigger = match self.trigger_ms {
            Some(ms) => format!("yes (+{ms}ms after updater start)"),
            None if self.stray_mode => "NO (updater finished or timed out first; no stray launched)".to_string(),
            None => "NO (updater finished or timed out first; no probe/hold taken)".to_string(),
        };
        let hash = match (self.hash_retries, self.hash_confirmed) {
            (Some(n), true) => format!("; hashes = TO after {n} retries"),
            (Some(n), false) => format!("; hashes NOT TO after {n} retries (stray launched anyway)"),
            (None, _) => String::new(),
        };
        let mut s = format!("pause-at {}: trigger reached: {trigger}{hash}", self.at);
        if let Some(r) = &self.commit_release {
            s.push_str(&format!("\n    commit release: {r}"));
        }
        if let Some((f, r)) = &self.probe {
            s.push_str(&format!("\n    probe-open {f} (GENERIC_READ, share read|write|delete, at the trigger): {r}"));
        }
        if let Some((f, r)) = &self.hold_at_trigger {
            s.push_str(&format!("\n    hold-at-trigger {f} (GENERIC_READ, no FILE_SHARE_DELETE, until updater exit): {r}"));
        }
        if self.trigger_ms.is_some() && !self.stray_mode {
            s.push_str(&format!("\n    no stray launched at the pause; suspended {} ms", self.suspended_ms));
        }
        if let (Some(_), Some(e)) = (self.trigger_ms, &self.stray_start_error) {
            s.push_str(&format!(
                "
    stray NOT started ({e}): no firefox.exe to run at the pause, so no stamp; suspended {} ms",
                self.suspended_ms
            ));
        } else if self.trigger_ms.is_some() && self.stray_mode {
            let stamp = match (&self.stamp, self.stamp_ms) {
                (Some(st), Some(ms)) => format!("yes, {} at +{ms}ms, updater suspended", st.version),
                _ => "NO (none within 20 s while suspended)".to_string(),
            };
            let exited = self.stray_exited.map_or(String::new(), |c| format!(" (exited on its own, code {c})"));
            s.push_str(&format!(
                "\n    stamp observed: {stamp}; stray-exit={}{}; stray alive at resume: {}{exited}; suspended {} ms",
                self.stray_exit.label(),
                if self.stray_visible { " (visible stray)" } else { "" },
                if self.stray_alive_at_resume { "yes" } else { "no" },
                self.suspended_ms
            ));
            if let Some(ss) = &self.stray_session {
                s.push_str(&format!("\n    {}", ss.summary()));
            }
        }
        s
    }
}

/// `--stray-before` (G12): a stray launched (on `ffprofile/`) before the
/// updater starts and kept running through the update. The updater's
/// callback lock (`CreateFileW(firefox.exe, DELETE | GENERIC_WRITE,
/// FILE_SHARE_DELETE | FILE_SHARE_WRITE)`, 10 attempts 100 ms apart in
/// `NS_main`) then fails on the running image and, on a sharing violation,
/// the updater proceeds without it.
pub struct StrayBeforeInfo {
    /// The stray's stamp, and ms from its launch (read before the updater starts).
    pub stamp: Option<Stamp>,
    pub stamp_ms: Option<u64>,
    /// Exit code if the stray exited before the updater started.
    pub exited_early: Option<i32>,
    pub alive_at_updater_start: bool,
    /// Still running when the updater exited (`None` = not checked).
    pub alive_at_updater_exit: Option<bool>,
    /// `callback app file open attempt N failed ...` lines in update.log.
    pub lock_attempts: usize,
    /// The last such line (message part).
    pub lock_last: Option<String>,
    /// Any `callback app file in use` line (the give-up decision).
    pub lock_in_use: Option<String>,
}

impl StrayBeforeInfo {
    pub fn render(&self) -> String {
        let stamp = match (&self.stamp, self.stamp_ms) {
            (Some(st), Some(ms)) => format!("{} at +{ms}ms", st.version),
            _ => "NONE before the updater started".to_string(),
        };
        let mut s = format!(
            "stray-before: stamp {stamp}; alive at updater start: {}{}; alive at updater exit: {}\n",
            if self.alive_at_updater_start { "yes" } else { "NO" },
            self.exited_early.map_or(String::new(), |c| format!(" (exited early, code {c})")),
            match self.alive_at_updater_exit {
                Some(true) => "yes",
                Some(false) => "no",
                None => "?",
            }
        );
        s.push_str(&format!(
            "  callback lock: {} failed open attempt(s) in update.log{}\n",
            self.lock_attempts,
            if self.lock_attempts == 0 { " (the lock was taken, or no callback)" } else { "" }
        ));
        if let Some(l) = &self.lock_last {
            s.push_str(&format!("    last: {l}\n"));
        }
        if let Some(l) = &self.lock_in_use {
            s.push_str(&format!("    then: {l}\n"));
        }
        s
    }
}

/// `--stray-before`: the stamp predates the updater; record it as such.
fn stray_before_seen(watch: &mut StampWatch, info: &Option<StrayBeforeInfo>) {
    if let Some(ms) = info.as_ref().and_then(|i| i.stamp_ms) {
        watch.seen = Some((ms, "<before the updater started (--stray-before)>".to_string()));
    }
}

/// `--stray-before`: add the callback-lock lines once the updater has exited.
fn finish_stray_before(info: Option<StrayBeforeInfo>, update_log: &Path) -> Option<StrayBeforeInfo> {
    info.map(|mut i| {
        (i.lock_attempts, i.lock_last, i.lock_in_use) = callback_lock_lines(update_log);
        i
    })
}

/// `--stray-before`: the callback-lock lines of update.log.
fn callback_lock_lines(update_log: &Path) -> (usize, Option<String>, Option<String>) {
    let text = fs::read_to_string(update_log).unwrap_or_default();
    let mut n = 0;
    let mut last = None;
    let mut in_use = None;
    for line in text.lines() {
        let msg = crate::logscan::log_msg(line);
        if msg.contains("callback app file open attempt") {
            n += 1;
            last = Some(msg.trim().to_string());
        } else if msg.contains("callback app file in use") && in_use.is_none() {
            in_use = Some(msg.trim().to_string());
        }
    }
    (n, last, in_use)
}

/// `--probe-open FILE` (G12): `CreateFileW(GENERIC_READ, FILE_SHARE_READ |
/// FILE_SHARE_WRITE | FILE_SHARE_DELETE, OPEN_EXISTING)`, closed at once.
fn probe_open(install_dir: &Path, rel: &str) -> String {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let path = install_dir.join(rel.replace('/', "\\"));
    let existed = path.exists();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut() as _,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let code = unsafe { GetLastError() };
        let name = match code {
            2 => " ERROR_FILE_NOT_FOUND",
            5 => " ERROR_ACCESS_DENIED",
            32 => " ERROR_SHARING_VIOLATION",
            _ => "",
        };
        format!(
            "FAILED, error {code}{name} ({}){}",
            std::io::Error::from_raw_os_error(code as i32).to_string().trim(),
            if existed { "" } else { "; the file did not exist" }
        )
    } else {
        unsafe { CloseHandle(h) };
        "opened (then closed)".to_string()
    }
}

/// `--kill-at-discard <FILE|first>` (G7): kill the updater inside
/// `Finish(OK)`, just before `backup_discard` deletes `FILE.moz-backup`.
pub struct KillAtDiscard {
    /// As given on the command line (`first` or FILE).
    pub label: String,
    /// Resolved install-relative FILE, `/`-separated.
    pub file: String,
    /// Install-relative `.moz-backup` files (`\`-separated, sorted) expected to
    /// be left: the backups of FILE's action and of every later action in
    /// forward (`Finish(OK)`) order.
    pub predicted: Vec<String>,
}

/// Per-attempt record of a `--kill-at-discard` attempt.
pub struct KillInfo {
    pub label: String,
    pub file: String,
    /// Milliseconds from updater start to the oplock being granted.
    pub armed_ms: Option<u64>,
    /// Last arm failure (retried until granted or the backup is gone).
    pub arm_error: Option<String>,
    /// Milliseconds from updater start to the break (= the kill).
    pub killed_ms: Option<u64>,
    /// Last update.log line when the oplock broke.
    pub log_at_kill: Option<String>,
    /// The updater exited within 10 s of `TerminateProcess`, before the
    /// oplock handle was closed (so the blocked delete never completed).
    pub exited_before_release: Option<bool>,
    /// `FILE.moz-backup` still there right after the oplock handle was closed.
    pub backup_survived: Option<bool>,
    /// Last `FINISH` line in update.log (timestamp stripped).
    pub last_finish: Option<String>,
    /// `last_finish` is FILE's (so no later `FINISH` ran).
    pub last_finish_is_file: bool,
    pub predicted: Vec<String>,
    /// `.moz-backup` files found after the attempt (`Outcome.backups`).
    pub left: Vec<String>,
}

impl KillInfo {
    /// Multi-line summary (newline-terminated), for the report and `kill-at-discard.txt`.
    pub fn render(&self) -> String {
        let mut s = format!(
            "kill-at-discard {} ({}.moz-backup; method: RH oplock on the backup, FILE_READ_ATTRIBUTES + full sharing)\n",
            self.label, self.file
        );
        let ms = |v: Option<u64>| v.map_or("never".to_string(), |ms| format!("+{ms}ms"));
        s.push_str(&format!("armed: {}", ms(self.armed_ms)));
        if let Some(e) = &self.arm_error {
            s.push_str(&format!(" (last arm error: {e})"));
        }
        s.push_str(&format!("; killed: {}\n", ms(self.killed_ms)));
        if self.killed_ms.is_none() {
            s.push_str("NOT REACHED: the updater exited or timed out before the oplock broke\n");
        }
        if let Some(l) = &self.log_at_kill {
            s.push_str(&format!("update.log at kill: {l}\n"));
        }
        let yn = |b: Option<bool>| match b {
            Some(true) => "yes",
            Some(false) => "NO",
            None => "-",
        };
        s.push_str(&format!(
            "updater exited before the oplock was released: {}; {}.moz-backup survived the release: {}\n",
            yn(self.exited_before_release),
            self.file,
            yn(self.backup_survived)
        ));
        s.push_str(&format!(
            "last FINISH line: {} ({})\n",
            self.last_finish.as_deref().unwrap_or("(none)"),
            if self.last_finish_is_file { "FILE's: no later FINISH ran" } else { "NOT FILE's" }
        ));
        let matches = self.predicted == self.left;
        s.push_str(&format!(
            "leftover .moz-backup: {} (predicted {}: {}) -> {}\n",
            self.left.len(),
            self.predicted.len(),
            self.predicted.join(", "),
            if matches { "as predicted" } else { "MISMATCH" }
        ));
        if !matches {
            s.push_str(&format!("  found: {}\n", self.left.join(", ")));
        }
        s
    }
}

/// Last `FINISH ...` message of update.log, timestamp stripped.
fn last_finish_line(update_log: &Path) -> Option<String> {
    let log = fs::read_to_string(update_log).ok()?;
    log.lines().map(log_msg).filter(|m| m.starts_with("FINISH ")).last().map(str::to_string)
}

/// O11: the natural-race stray (adaptive / `--delays` launch): its `spawn()`
/// result and, if it exited on its own before the teardown, when and how.
/// A `--headless` stray does not exit on its own (the launcher process waits
/// for the browser), so any exit here means it could not run.
pub struct StrayInfo {
    /// `Ok(pid)` or the spawn error (e.g. `firefox.exe` still empty or held).
    pub spawn: Result<u32, String>,
    /// (ms after launch, exit code): exited before the teardown.
    pub exited: Option<(u64, i32)>,
}

impl StrayInfo {
    /// The stray did not run through the attempt.
    pub fn failed(&self) -> bool {
        self.spawn.is_err() || self.exited.is_some()
    }

    pub fn render(&self) -> String {
        match (&self.spawn, self.exited) {
            (Err(e), _) => format!("stray: NOT started (spawn failed: {e})"),
            (Ok(pid), Some((ms, code))) => format!(
                "stray: pid {pid} EXITED on its own at +{ms}ms, code {code} (0x{:08X})",
                code as u32
            ),
            (Ok(pid), None) => format!("stray: pid {pid}, running until the teardown"),
        }
    }
}

/// First appearance of the stray's `compatibility.ini`, polled while the
/// updater runs and through the post-exit hold.
struct StampWatch<'a> {
    stamp_file: std::path::PathBuf,
    update_log: &'a Path,
    stray_start: Instant,
    seen: Option<(u64, String)>,
    /// O11 (natural race): the stray's process, polled for an early exit.
    stray: Option<std::process::Child>,
    stray_spawn: Option<Result<u32, String>>,
    stray_exit: Option<(u64, i32)>,
    /// SR-D1: `compatibility.ini` as found at the start (a seeded profile
    /// already has FROM's stamp): its stamp and mtime. `None` = absent.
    initial: Option<(Option<Stamp>, Option<std::time::SystemTime>)>,
}

/// `compatibility.ini`'s stamp and mtime, `None` if absent.
fn stamp_state(stamp_file: &Path) -> Option<(Option<Stamp>, Option<std::time::SystemTime>)> {
    let m = fs::metadata(stamp_file).ok()?;
    let dir = stamp_file.parent().unwrap_or(stamp_file);
    Some((Stamp::read(dir), m.modified().ok()))
}

impl<'a> StampWatch<'a> {
    fn new(profile_dir: &Path, update_log: &'a Path) -> Self {
        let stamp_file = profile_dir.join("compatibility.ini");
        let initial = stamp_state(&stamp_file);
        StampWatch {
            stamp_file,
            update_log,
            stray_start: Instant::now(),
            seen: None,
            stray: None,
            stray_spawn: None,
            stray_exit: None,
            initial,
        }
    }

    /// The stamp is new: `compatibility.ini` appeared, or (SR-D1, a seeded
    /// profile) its stamp or mtime changed since the start. Without a
    /// pre-existing file this is the old "file exists" test.
    fn stamp_is_new(&self) -> bool {
        match (&self.initial, stamp_state(&self.stamp_file)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(init), Some(now)) => *init != now,
        }
    }

    /// The current stamp if it is new (`stamp_is_new`).
    fn new_stamp(&self) -> Option<Stamp> {
        if self.stamp_is_new() {
            Stamp::read(self.stamp_file.parent().unwrap_or(&self.stamp_file))
        } else {
            None
        }
    }

    /// O11: record the natural-race stray's `spawn()` result and keep the
    /// process so `poll` notices if it exits on its own.
    fn set_stray(&mut self, spawned: std::io::Result<std::process::Child>) {
        match spawned {
            Ok(ff) => {
                self.stray_spawn = Some(Ok(ff.id()));
                self.stray = Some(ff);
            }
            Err(e) => {
                println!("    stray firefox.exe NOT started: {e}");
                self.stray_spawn = Some(Err(e.to_string()));
            }
        }
    }

    fn poll_stray(&mut self) {
        if self.stray_exit.is_some() {
            return;
        }
        if let Some(ff) = self.stray.as_mut() {
            if let Ok(Some(status)) = ff.try_wait() {
                self.stray_exit = Some((self.stray_start.elapsed().as_millis() as u64, status.code().unwrap_or(-1)));
            }
        }
    }

    /// O11: the teardown of the natural-race stray (a last exit check, then
    /// `kill_tree`); returns what was recorded.
    fn end_stray(&mut self) -> Option<StrayInfo> {
        self.poll_stray();
        if let Some(mut ff) = self.stray.take() {
            kill_tree(ff.id());
            let _ = ff.wait();
        }
        let spawn = self.stray_spawn.take()?;
        Some(StrayInfo { spawn, exited: self.stray_exit })
    }

    fn poll(&mut self, updater_exited: bool) {
        self.poll_tagged(if updater_exited { " [after updater exit]" } else { "" });
    }

    /// `poll`, appending `tag` to the recorded update.log line.
    fn poll_tagged(&mut self, tag: &str) {
        self.poll_stray();
        if self.seen.is_some() || !self.stamp_is_new() {
            return;
        }
        let ms = self.stray_start.elapsed().as_millis() as u64;
        let mut line = last_nonempty_line(self.update_log).unwrap_or_else(|| "<no log yet>".to_string());
        line.push_str(tag);
        self.seen = Some((ms, line));
    }

    /// `wait_with_timeout`, polling the stamp every ~20 ms.
    fn wait_updater(&mut self, proc: &mut std::process::Child, timeout: Duration) -> Option<i32> {
        let start = Instant::now();
        loop {
            match proc.try_wait() {
                Ok(Some(status)) => {
                    self.poll(false);
                    return Some(status.code().unwrap_or(-1));
                }
                Ok(None) => {
                    self.poll(false);
                    if start.elapsed() >= timeout {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
    }

    /// Sleep `d` (the post-exit hold), still polling the stamp.
    fn hold(&mut self, d: Duration) {
        let start = Instant::now();
        while start.elapsed() < d {
            self.poll(true);
            thread::sleep(Duration::from_millis(20));
        }
        self.poll(true);
    }
}

pub fn launch_during_update(
    install_base: &Path,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    mar_file: &Path,
    run_dir: &Path,
    launch_delay_ms: u64,
    callback: Option<CallbackProfile>,
    simulate_removefile: bool,
    windbgx: bool,
    custom_updater: Option<&Path>,
    force_fail: bool,
    launch_during: Option<&str>,
    hold: Option<&str>,
    no_stray: bool,
    stray_before: bool,
    pause: Option<&PauseSpec>,
    kill: Option<&KillAtDiscard>,
    staged: bool,
    injections: &Injections,
    expected: &ExpectedStamps,
    scanner: Option<crate::scanner::ScanSpec>,
    seed: Option<SeedHook>,
) -> Result<Outcome, String> {
    // --scanner (G15): started by the inner function just before the updater,
    // stopped by the updater's exit; collected here whichever path ran.
    let mut scan_slot: Option<crate::scanner::Scanner> = None;
    // --callback-profile same (G16): watched from the updater's start.
    let mut cb_slot: Option<CallbackWatch> = None;
    // --fill-to (I1): the filler created after staging.
    let mut fill_slot: Option<FillInfo> = None;
    let r = launch_during_update_inner(
        install_base, from_manifest, to_manifest, mar_file, run_dir, launch_delay_ms, callback,
        simulate_removefile, windbgx, custom_updater, force_fail, launch_during, hold, no_stray,
        stray_before, pause, kill, staged, injections, expected, scanner, &mut scan_slot, &mut cb_slot,
        &mut fill_slot, seed,
    );
    let scan = scan_slot.map(|s| s.finish());
    let cb = cb_slot.map(|w| w.finish());
    let mut o = r?;
    o.callback = cb;
    o.fill = fill_slot;
    if let Some(mut info) = scan {
        info.correlate(&run_dir.join("patch").join("update.log"), &install_path(run_dir));
        o.scanner = Some(info);
    }
    if !injections.corrupt_sources.is_empty() {
        apply_injected(&mut o, injections, run_dir, from_manifest, to_manifest, expected)?;
    }
    if injections.active() {
        // --staged: the failure triggers act on the staging step, whose log
        // was saved to stage\ before the replace request overwrote it.
        let log = if staged { run_dir.join("stage").join("update.log") } else { run_dir.join("patch").join("update.log") };
        o.injections = Some(injection_report(
            &install_path(run_dir),
            &log,
            injections,
            from_manifest,
            to_manifest,
        ));
    }
    Ok(o)
}

/// `--chain` (G8) step 2 (and G9-run's step 3): run the tree's own
/// (installed) `updater.exe` on `mar_file`, in place and non-staged like step
/// 1 (same callback args), with no stray, on the existing `run_dir/install`
/// (step 1's tree, `ffprofile/` stamped by TO in between). `patch/` is
/// recreated (the previous step's copies must be saved first). `injections`
/// are this step's failure triggers (`--block-draft`, `--corrupt-source` built
/// against the installed files); `from_manifest` / `to_manifest` / `expected`
/// are this step's references. `staged` (`--staged` with `--chain`): staging
/// then the replace request, as `--staged` (`run_staged`; its staging log in
/// `run_dir/stage/`). `kill` (O28, `--chain-kill-at-discard`, non-staged
/// only): step 2 is killed in `Finish(OK)` as step 1 (`watch_kill_at_discard`).
pub fn chain_step2(
    run_dir: &Path,
    mar_file: &Path,
    staged: bool,
    callback: Option<CallbackProfile>,
    injections: &Injections,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    expected: &ExpectedStamps,
    custom_updater: Option<&Path>,
    kill: Option<&KillAtDiscard>,
) -> Result<Outcome, String> {
    let install_dir = install_path(run_dir);
    // SR-O6: the step's callback cannot update itself.
    let _update_lock = crate::update_lock::hold(&install_dir);
    let patch_dir = run_dir.join("patch");
    remove_tree_retry(&patch_dir)?;
    fs::create_dir_all(&patch_dir).map_err(|e| format!("create patch dir: {e}"))?;
    fs::copy(mar_file, patch_dir.join("update.mar")).map_err(|e| format!("stage update.mar: {e}"))?;
    fs::write(patch_dir.join("update.status"), b"pending").map_err(|e| format!("write update.status: {e}"))?;
    fs::create_dir_all(install_dir.join("updating")).map_err(|e| format!("create updating\\: {e}"))?;
    let firefox = install_dir.join("firefox.exe");
    if !install_dir.join("updater.exe").exists() {
        return Err(format!("chain step 2: installed updater.exe not found: {}", install_dir.display()));
    }
    // --chain-custom-updater (H3-run): run the given build, as --custom-updater.
    let updater = match custom_updater {
        None => install_dir.join("updater.exe"),
        Some(src) => {
            let dst = install_dir.join("updater-custom.exe");
            fs::copy(src, &dst).map_err(|e| format!("copy custom updater to {}: {e}", dst.display()))?;
            println!("    chain step 2: installed custom updater as updater-custom.exe");
            dst
        }
    };

    let mut held: Vec<HeldFile> = Vec::new();
    plant_corrupt_sources(&install_dir, injections.corrupt_sources)?;
    if let Some(rel) = injections.block_draft {
        let draft_rel = format!("{rel}.moz-draft");
        let path = install_dir.join(draft_rel.replace('/', "\\"));
        fs::write(&path, b"bug1681745-repro --block-draft\r\n")
            .map_err(|e| format!("--block-draft: write {}: {e}", path.display()))?;
        held.push(HeldFile::open(&install_dir, &draft_rel, "--block-draft")?);
    }

    if staged {
        let (info, exit, crashreporter_found) = run_staged(
            &install_dir, &patch_dir, run_dir, &updater, &firefox, callback, held, from_manifest, to_manifest, &[],
        )?;
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            "<no stray launched (--chain step, --staged)>".to_string(), crashreporter_found,
            false, false, expected, None,
        )?;
        o.staged = Some(info);
        if !injections.corrupt_sources.is_empty() {
            apply_injected(&mut o, injections, run_dir, from_manifest, to_manifest, expected)?;
        }
        if injections.active() {
            o.injections = Some(injection_report(
                &install_dir,
                &run_dir.join("stage").join("update.log"),
                injections,
                from_manifest,
                to_manifest,
            ));
        }
        return Ok(o);
    }

    let mut args: Vec<String> = vec![
        "3".to_string(),
        patch_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        "first".to_string(),
        "0".to_string(),
    ];
    if let Some(mode) = callback {
        push_callback_args(&mut args, &install_dir, &firefox, run_dir, mode)?;
    }
    let mut proc = Command::new(&updater)
        .current_dir(&install_dir)
        .args(&args)
        .env("MOZ_NO_REMOTE", "1")
        .spawn()
        .map_err(|e| format!("chain step 2: start installed updater.exe: {e}"))?;
    if let Some(k) = kill {
        let start = Instant::now();
        let (exit, mut info, crashreporter_found) =
            watch_kill_at_discard(&mut proc, &install_dir, &patch_dir.join("update.log"), k, start)?;
        drop(held);
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            "<no stray launched (--chain step, --chain-kill-at-discard)>".to_string(), crashreporter_found,
            false, false, expected, None,
        )?;
        let mut left = o.backups.clone();
        left.sort();
        info.left = left;
        o.kill = Some(info);
        return Ok(o);
    }
    let exit = wait_with_timeout(&mut proc, Duration::from_secs(120)).unwrap_or_else(|| {
        let _ = proc.kill();
        let _ = proc.wait();
        -1
    });
    drop(held);
    // Let the callback start (as the sweep's post-exit hold), then tear down.
    thread::sleep(Duration::from_millis(1500));
    let crashreporter_found = kill_firefox_in(&install_dir);
    cleanup_firefox_registrations(&install_dir);
    thread::sleep(Duration::from_millis(800));

    let mut o = finish_classify(
        from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
        "<no stray launched (--chain step)>".to_string(), crashreporter_found,
        false, false, expected, None,
    )?;
    if !injections.corrupt_sources.is_empty() {
        apply_injected(&mut o, injections, run_dir, from_manifest, to_manifest, expected)?;
    }
    if injections.active() {
        o.injections = Some(injection_report(
            &install_dir,
            &patch_dir.join("update.log"),
            injections,
            from_manifest,
            to_manifest,
        ));
    }
    Ok(o)
}

/// `--chain` step 2 `--corrupt-source FILE`: FILE's *installed* content (after
/// step 1 and the TO launch) with one byte flipped at `offset` (see
/// `corrupt_offset` in main.rs). Returns `None` if FILE is missing or empty.
pub fn corrupt_installed(install_dir: &Path, file: &str, offset_of: impl Fn(&[u8]) -> u64) -> Result<Option<CorruptSource>, String> {
    let path = install_dir.join(file.replace('/', "\\"));
    let Ok(mut bytes) = fs::read(&path) else { return Ok(None) };
    if bytes.is_empty() {
        return Ok(None);
    }
    let offset = offset_of(&bytes);
    bytes[offset as usize] ^= 0xFF;
    let byte = bytes[offset as usize];
    let hash = crate::manifest::hash_bytes(&bytes);
    Ok(Some(CorruptSource { file: file.to_string(), offset, byte, hash }))
}

/// Write each `--stale-backup` `FILE.moz-backup` into `install_dir`.
fn plant_stale_backups(install_dir: &Path, stale: &[StaleBackup]) -> Result<(), String> {
    for sb in stale {
        let path = install_dir.join(format!("{}.moz-backup", sb.file.replace('/', "\\")));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(&path, &sb.bytes).map_err(|e| format!("--stale-backup: write {}: {e}", path.display()))?;
        println!(
            "    stale-backup: planted {}.moz-backup ({}, {} bytes)",
            sb.file,
            sb.source,
            sb.bytes.len()
        );
    }
    Ok(())
}

/// Flip each `--corrupt-source` byte in `install_dir` (in place, size kept),
/// then check the file has the expected injected hash.
fn plant_corrupt_sources(install_dir: &Path, corrupt: &[CorruptSource]) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    for c in corrupt {
        let path = install_dir.join(c.file.replace('/', "\\"));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| format!("--corrupt-source: open {}: {e}", path.display()))?;
        f.seek(SeekFrom::Start(c.offset))
            .and_then(|_| f.write_all(&[c.byte]))
            .map_err(|e| format!("--corrupt-source: write {}: {e}", path.display()))?;
        drop(f);
        if crate::manifest::hash_file(&path)? != c.hash {
            return Err(format!(
                "--corrupt-source {}: the installed file does not have the expected injected content \
                 (the staged tree differs from the FROM base?)",
                c.file
            ));
        }
        println!("    corrupt-source: flipped the byte at offset {} of {}", c.offset, c.file);
    }
    Ok(())
}

/// `--kill-at-discard` (G7; O28: also a `--chain` step 2): poll the running
/// updater, arm the RH oplock on `FILE.moz-backup` once it exists and
/// terminate the updater unacknowledged when the oplock breaks (the discard
/// in `Finish(OK)`). Returns the exit code, the `KillInfo` (without `left`)
/// and whether a crash reporter was found at the teardown.
fn watch_kill_at_discard(
    updater_proc: &mut std::process::Child,
    install_dir: &Path,
    update_log: &Path,
    k: &KillAtDiscard,
    start: Instant,
) -> Result<(i32, KillInfo, bool), String> {
    let updater_timeout = Duration::from_secs(120);
    let mut info = KillInfo {
        label: k.label.clone(),
        file: k.file.clone(),
        armed_ms: None,
        arm_error: None,
        killed_ms: None,
        log_at_kill: None,
        exited_before_release: None,
        backup_survived: None,
        last_finish: None,
        last_finish_is_file: false,
        predicted: k.predicted.clone(),
        left: Vec::new(),
    };
    let backup = install_dir.join(format!("{}.moz-backup", k.file.replace('/', "\\")));
    let mut oplock: Option<DraftOplock> = None;
    let exit: i32 = loop {
        match updater_proc.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {}
            Err(e) => {
                let _ = updater_proc.kill();
                return Err(format!("poll updater: {e}"));
            }
        }
        match &oplock {
            None if backup.exists() => match DraftOplock::arm_backup(install_dir, &k.file) {
                Ok(o) => {
                    info.armed_ms = Some(start.elapsed().as_millis() as u64);
                    oplock = Some(o);
                }
                Err(e) => info.arm_error = Some(e),
            },
            Some(o) if o.broken() => {
                info.killed_ms = Some(start.elapsed().as_millis() as u64);
                let _ = updater_proc.kill();
                let code = wait_with_timeout(updater_proc, Duration::from_secs(10));
                info.exited_before_release = Some(code.is_some());
                info.log_at_kill = last_nonempty_line(update_log);
                break code.unwrap_or(-1);
            }
            _ => {}
        }
        if start.elapsed() >= updater_timeout {
            let _ = updater_proc.kill();
            let _ = updater_proc.wait();
            break -1;
        }
        // Busy-poll (yield only): the window between FILE's backup_create
        // and its discard can be a few milliseconds.
        thread::yield_now();
    };
    let crashreporter_found = kill_firefox_in(install_dir);
    let was_armed = oplock.is_some();
    drop(oplock);
    if info.killed_ms.is_some() {
        info.backup_survived = Some(backup.exists());
        if info.exited_before_release == Some(false) {
            let _ = updater_proc.wait();
        }
    } else if was_armed {
        println!("    kill-at-discard: oplock armed but never broken");
    }
    println!(
        "    kill-at-discard {}: {}",
        k.label,
        match info.killed_ms {
            Some(ms) => format!("updater killed at +{ms}ms"),
            None => "NOT reached".to_string(),
        }
    );
    cleanup_firefox_registrations(install_dir);
    thread::sleep(Duration::from_millis(800));
    info.last_finish = last_finish_line(update_log);
    info.last_finish_is_file = info.last_finish.as_deref().is_some_and(|l| {
        l.split_once(' ')
            .and_then(|(_, rest)| rest.split_once(' '))
            .is_some_and(|(_, target)| target.replace('\\', "/") == k.file)
    });
    Ok((exit, info, crashreporter_found))
}

fn launch_during_update_inner(
    install_base: &Path,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    mar_file: &Path,
    run_dir: &Path,
    launch_delay_ms: u64,
    callback: Option<CallbackProfile>,
    simulate_removefile: bool,
    windbgx: bool,
    custom_updater: Option<&Path>,
    force_fail: bool,
    launch_during: Option<&str>,
    hold: Option<&str>,
    no_stray: bool,
    stray_before: bool,
    pause: Option<&PauseSpec>,
    kill: Option<&KillAtDiscard>,
    staged: bool,
    injections: &Injections,
    expected: &ExpectedStamps,
    scanner: Option<crate::scanner::ScanSpec>,
    scan_slot: &mut Option<crate::scanner::Scanner>,
    cb_slot: &mut Option<CallbackWatch>,
    fill_slot: &mut Option<FillInfo>,
    seed: Option<SeedHook>,
) -> Result<Outcome, String> {
    let install_dir = install_path(run_dir);
    let patch_dir = run_dir.join("patch");
    let profile_dir = run_dir.join("ffprofile");
    // SR-O6: no Firefox of this attempt (stray, callback, seed) can update itself.
    let _update_lock = crate::update_lock::hold(&install_dir);

    if run_dir.exists() {
        fs::remove_dir_all(run_dir).map_err(|e| format!("clean {}: {e}", run_dir.display()))?;
    }
    // --install-root (I1): a leftover of an aborted attempt of the same name.
    if install_root().is_some() {
        remove_tree_retry(&install_parent(run_dir))?;
        println!("    install-root: install at {}", install_dir.display());
    }
    copy_tree(install_base, &install_dir)?;

    if let Some(src) = custom_updater {
        let dst = install_dir.join("updater-custom.exe");
        fs::copy(src, &dst).map_err(|e| format!("copy custom updater to {}: {e}", dst.display()))?;
        println!("    installed custom updater as updater-custom.exe");
    }

    if force_fail {
        fs::write(install_dir.join("WILLFAIL"), b"")
            .map_err(|e| format!("write WILLFAIL: {e}"))?;
    }

    fs::create_dir_all(&patch_dir).map_err(|e| format!("create patch dir: {e}"))?;
    fs::copy(mar_file, patch_dir.join("update.mar")).map_err(|e| format!("stage update.mar: {e}"))?;
    fs::write(patch_dir.join("update.status"), b"pending")
        .map_err(|e| format!("write update.status: {e}"))?;
    fs::create_dir_all(install_dir.join("updating")).map_err(|e| format!("create updating\\: {e}"))?;
    fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {e}"))?;
    write_harness_user_js(&profile_dir)?;

    let updater = if custom_updater.is_some() {
        install_dir.join("updater-custom.exe")
    } else {
        install_dir.join("updater.exe")
    };
    let firefox = install_dir.join("firefox.exe");
    if !updater.exists() {
        return Err(format!("updater.exe not found: {}", updater.display()));
    }
    if !firefox.exists() {
        return Err(format!("firefox.exe not found: {}", firefox.display()));
    }

    // --- --seed-session (SR-D1): FROM seeds ffprofile/ on the staged tree,
    // before any failure trigger is planted or held and before the updater.
    if let Some(seed) = seed {
        seed(&install_dir, &profile_dir)?;
    }

    if simulate_removefile {
        let deplibs = install_dir.join("dependentlibs.list");
        let deplibs_backup = install_dir.join("dependentlibs.list.moz-backup");
        match fs::rename(&deplibs, &deplibs_backup) {
            Ok(()) => {
                println!("    REMOVEFILE dependentlibs.list: renamed to .moz-backup");
            }
            Err(e) => {
                println!("    REMOVEFILE dependentlibs.list: rename blocked ({e})");
                println!("    simulated update failure");
                return finish_classify(
                    from_manifest, to_manifest, &install_dir, &patch_dir, run_dir,
                    1, "simulated REMOVEFILE failure".to_string(), false,
                    custom_updater.is_some(), force_fail, expected, None,
                );
            }
        }
    }

    // --- --hold: open after staging, before the updater starts -------------
    // --stale-backup / --block-draft: planted here too (after staging, before
    // the updater); the --block-draft handle is released with the --hold one.
    let mut held: Vec<HeldFile> = Vec::new();
    if let Some(rel) = hold {
        held.push(HeldFile::open(&install_dir, rel, "--hold")?);
    }
    plant_stale_backups(&install_dir, injections.stale_backups)?;
    plant_corrupt_sources(&install_dir, injections.corrupt_sources)?;
    if let Some(rel) = injections.block_draft {
        let draft_rel = format!("{rel}.moz-draft");
        let path = install_dir.join(draft_rel.replace('/', "\\"));
        fs::write(&path, b"bug1681745-repro --block-draft\r\n")
            .map_err(|e| format!("--block-draft: write {}: {e}", path.display()))?;
        held.push(HeldFile::open(&install_dir, &draft_rel, "--block-draft")?);
    }
    // --fill-to (I1): last, so the free space it measures is after staging
    // and every planted file.
    if let Some(spec) = injections.fill {
        let info = plant_filler(&install_parent(run_dir), spec)?;
        print!("{}", indent4(&info.render()));
        *fill_slot = Some(info);
    }

    // --- --staged (G10): staging, then the replace request; no stray -------
    if staged {
        let ignore: Vec<&str> = if custom_updater.is_some() {
            vec!["updater-custom.exe", "update_telemetry.json"]
        } else {
            vec!["update_telemetry.json"]
        };
        let (info, exit, crashreporter_found) = run_staged(
            &install_dir, &patch_dir, run_dir, &updater, &firefox, callback, held, from_manifest, to_manifest, &ignore,
        )?;
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            "<no stray launched (--staged)>".to_string(), crashreporter_found,
            custom_updater.is_some(), force_fail, expected, None,
        )?;
        o.staged = Some(info);
        return Ok(o);
    }

    // --- --stray-before (G12): a stray running before the updater starts, so
    // the updater's callback lock on firefox.exe fails (running image). Wait
    // for its stamp (it is then well past loading firefox.exe), then go on.
    let mut sb_proc: Option<std::process::Child> = None;
    let mut sb_info: Option<StrayBeforeInfo> = None;
    if stray_before {
        // SR-D1: on a seeded profile FROM's stamp is already there and FROM
        // does not rewrite it; its first session write then marks "started".
        let initial = stamp_state(&profile_dir.join("compatibility.ini"));
        let t0_sys = std::time::SystemTime::now();
        let recovery = profile_dir.join("sessionstore-backups").join("recovery.jsonlz4");
        let started = || -> Option<Stamp> {
            let now = stamp_state(&profile_dir.join("compatibility.ini"));
            let written = fs::metadata(&recovery).and_then(|m| m.modified()).is_ok_and(|t| t >= t0_sys);
            match (&initial, now) {
                (_, None) => None,
                (None, Some(_)) => Stamp::read(&profile_dir),
                (Some(init), Some(now)) if *init != now || written => Stamp::read(&profile_dir),
                _ => None,
            }
        };
        let mut ff = firefox_command(&firefox, &install_dir, &profile_dir)
            .spawn()
            .map_err(|e| format!("--stray-before: start firefox.exe: {e}"))?;
        let t0 = Instant::now();
        let mut info = StrayBeforeInfo {
            stamp: None,
            stamp_ms: None,
            exited_early: None,
            alive_at_updater_start: false,
            alive_at_updater_exit: None,
            lock_attempts: 0,
            lock_last: None,
            lock_in_use: None,
        };
        let deadline = t0 + Duration::from_secs(30);
        loop {
            if let Some(st) = started() {
                info.stamp_ms = Some(t0.elapsed().as_millis() as u64);
                info.stamp = Some(st);
                break;
            }
            if let Ok(Some(status)) = ff.try_wait() {
                info.exited_early = Some(status.code().unwrap_or(-1));
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(1000));
        info.alive_at_updater_start = matches!(ff.try_wait(), Ok(None));
        if let (false, None, Ok(Some(status))) = (info.alive_at_updater_start, info.exited_early, ff.try_wait()) {
            info.exited_early = Some(status.code().unwrap_or(-1));
        }
        println!(
            "    stray-before: pid {}, stamp {}, alive at updater start: {}",
            ff.id(),
            info.stamp.as_ref().map_or("NONE".to_string(), |st| format!("{} at +{}ms", st.version, info.stamp_ms.unwrap_or(0))),
            if info.alive_at_updater_start { "yes" } else { "NO" }
        );
        sb_proc = Some(ff);
        sb_info = Some(info);
    }
    // Teardown for --stray-before, after the updater exited: record, kill.
    let end_stray_before = |sb_proc: &mut Option<std::process::Child>, sb_info: &mut Option<StrayBeforeInfo>| {
        if let (Some(ff), Some(info)) = (sb_proc.as_mut(), sb_info.as_mut()) {
            info.alive_at_updater_exit = Some(matches!(ff.try_wait(), Ok(None)));
            kill_tree(ff.id());
            let _ = ff.wait();
        }
        *sb_proc = None;
    };

    // --- --scanner (G15): watch install\ from before the updater starts ----
    if let Some(spec) = scanner {
        *scan_slot = Some(crate::scanner::Scanner::start(&install_dir, spec)?);
    }

    // --- Start the updater ------------------------------------------------
    let mut updater_args: Vec<String> = vec![
        "3".to_string(),
        patch_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        "first".to_string(),
        "0".to_string(),
    ];
    if let Some(mode) = callback {
        push_callback_args(&mut updater_args, &install_dir, &firefox, run_dir, mode)?;
    }
    let mut updater_proc = if windbgx {
        let mut cmd = Command::new("WinDbgX.exe");
        cmd.current_dir(&install_dir)
            .arg(&updater)
            .args(&updater_args)
            .env("MOZ_NO_REMOTE", "1");
        println!("    launching updater.exe under WinDbgX (timeout extended to 1h)");
        cmd.spawn().map_err(|e| format!("start WinDbgX.exe: {e}"))?
    } else {
        let mut cmd = Command::new(&updater);
        cmd.current_dir(&install_dir).args(&updater_args);
        remote_env(&mut cmd);
        // --callback-visible (SR-O12): the callback has no stdout (the
        // updater's `WinLaunchChild` inherits no handles), so its dump()
        // output goes to a MOZ_LOG file through the environment it inherits.
        if callback_visible() && callback == Some(CallbackProfile::Same) {
            cmd.env("MOZ_LOG", CALLBACK_MOZ_LOG).env("MOZ_LOG_FILE", run_dir.join(CALLBACK_LOG_STEM).as_os_str());
        }
        cmd.spawn().map_err(|e| format!("start updater.exe: {e}"))?
    };
    if let Some(s) = scan_slot.as_ref() {
        s.set_updater(updater_proc.id());
    }
    if callback == Some(CallbackProfile::Same) && kill.is_none() {
        let remote = callback_remote().then(|| RemoteCtx {
            run: run_name(run_dir),
            install_dir: install_dir.clone(),
            console: run_dir.join("stray-console.txt"),
        });
        let visible = callback_visible().then(|| VisibleCtx {
            install: install_dir.clone(),
            profile: profile_dir.clone(),
            run_dir: run_dir.to_path_buf(),
        });
        *cb_slot = Some(CallbackWatch::start(updater_proc.id(), remote, visible));
    }
    // Before the teardown kills Firefox: let the callback run to its end (a
    // closed message box) while the stray, if kept, is still alive.
    let settle_callback = |cb: &Option<CallbackWatch>| {
        if let Some(w) = cb {
            w.settle(CALLBACK_SETTLE);
        }
    };

    let update_log = patch_dir.join("update.log");
    let start = Instant::now();

    // --kill-at-discard (G7): no stray. Arm an oplock on FILE.moz-backup as
    // soon as its backup_create has run; the first open that breaks it is
    // backup_discard in Finish(OK). On the break, terminate the updater
    // without acknowledging (its delete stays blocked until it dies).
    if let Some(k) = kill {
        let (exit, mut info, crashreporter_found) = watch_kill_at_discard(&mut updater_proc, &install_dir, &update_log, k, start)?;
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            "<no stray launched (--kill-at-discard)>".to_string(), crashreporter_found,
            custom_updater.is_some(), force_fail, expected, None,
        )?;
        let mut left = o.backups.clone();
        left.sort();
        info.left = left;
        o.kill = Some(info);
        return Ok(o);
    }

    // --no-stray: no Firefox is launched by the harness (the updater callback,
    // if any, still runs). Only the updater and the optional --hold act.
    // --stray-before without --pause-at: the same, with the early stray running.
    // (--no-stray with --pause-at: G12 --probe-open / --hold-at-trigger, below.)
    if pause.is_none() && (no_stray || stray_before) {
        let updater_timeout = if windbgx { Duration::from_secs(3600) } else { Duration::from_secs(120) };
        let mut watch = StampWatch::new(&profile_dir, &update_log);
        stray_before_seen(&mut watch, &sb_info);
        let exit = watch.wait_updater(&mut updater_proc, updater_timeout)
            .unwrap_or_else(|| {
                let _ = updater_proc.kill();
                -1
            });
        drop(held);
        watch.hold(Duration::from_millis(1500));
        settle_callback(cb_slot);
        end_stray_before(&mut sb_proc, &mut sb_info);
        let crashreporter_found = kill_firefox_in(&install_dir);
        cleanup_firefox_registrations(&install_dir);
        thread::sleep(Duration::from_millis(800));
        if simulate_removefile {
            removefile_rollback(&install_dir);
        }
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            if stray_before { "<stray launched before the updater (--stray-before)>" } else { "<no stray launched (--no-stray)>" }.to_string(),
            crashreporter_found, custom_updater.is_some(), force_fail, expected, watch.seen,
        )?;
        o.hold = hold.map(str::to_string);
        o.stray_before = finish_stray_before(sb_info, &update_log);
        return Ok(o);
    }

    // --pause-at: suspend the updater at the trigger, launch the stray while
    // it is frozen, wait for its stamp, optionally kill it, then resume. No
    // disk thrash: the pause, not contention, holds the window open.
    if let Some(spec) = pause {
        let updater_timeout = Duration::from_secs(120);
        let pid = updater_proc.id();
        let mut info = PauseInfo {
            at: spec.at.label().to_string(),
            stray_exit: spec.stray_exit,
            trigger_ms: None,
            hash_retries: None,
            hash_confirmed: false,
            stamp: None,
            stamp_ms: None,
            stray_exited: None,
            stray_alive_at_resume: false,
            stray_start_error: None,
            stray_visible: spec.stray_visible,
            stray_session: None,
            suspended_ms: 0,
            commit_release: None,
            stray_mode: spec.launches_stray(),
            probe: None,
            hold_at_trigger: None,
        };
        let mut oplock: Option<DraftOplock> = None;
        let mut arm_error: Option<String> = None;
        let fail = |proc: &mut std::process::Child, e: String| -> Result<Outcome, String> {
            let _ = proc.kill();
            let _ = proc.wait();
            Err(e)
        };

        // 1. Poll the trigger every ~1 ms.
        let reached = loop {
            match updater_proc.try_wait() {
                Ok(Some(_)) => break false,
                Ok(None) => {}
                Err(e) => return fail(&mut updater_proc, format!("poll updater: {e}")),
            }
            if let PauseAt::Commit(f) = &spec.at {
                match &oplock {
                    // Arm as soon as the draft has its full TO size (still in
                    // DRAFT; update.log is too buffered to catch EXECUTE, whose
                    // renames take milliseconds). Retry until granted.
                    None if draft_complete(&install_dir, f, to_manifest) => {
                        match DraftOplock::arm(&install_dir, f) {
                            Ok(o) => oplock = Some(o),
                            Err(e) => arm_error = Some(e),
                        }
                    }
                    Some(o) if o.broken() => break true,
                    _ => {}
                }
            } else if pause_trigger(&spec.at, &install_dir, to_manifest) {
                break true;
            }
            if start.elapsed() >= updater_timeout {
                break false;
            }
            // G12 actions: busy-poll (yield only), as --kill-at-discard does.
            // For firefox.exe (last in partials from 155 on) the window between
            // its commit and its backup_discard is a few ms of FINISH lines.
            if spec.launches_stray() {
                thread::sleep(Duration::from_millis(1));
            } else {
                thread::yield_now();
            }
        };

        let mut crashreporter_found = false;
        let mut stray: Option<std::process::Child> = None;
        let mut watch = StampWatch::new(&profile_dir, &update_log);
        stray_before_seen(&mut watch, &sb_info);
        let phase_at_launch;
        if reached {
            info.trigger_ms = Some(start.elapsed().as_millis() as u64);
            // 1'. G12 actions, right at the trigger and before the suspend call:
            // the thread-snapshot suspend takes long enough for a post-fix
            // updater to discard firefox.exe.moz-backup first (observed with
            // --stray-before: the open found the backup already moved away).
            if let Some(f) = &spec.probe_open {
                let r = probe_open(&install_dir, f);
                println!("    probe-open {f}: {r}");
                info.probe = Some((f.clone(), r));
            }
            if let Some(f) = &spec.hold_at_trigger {
                let r = match HeldFile::open(&install_dir, f, "--hold-at-trigger") {
                    Ok(h) => {
                        held.push(h);
                        "held".to_string()
                    }
                    Err(e) => format!("FAILED: {e}"),
                };
                info.hold_at_trigger = Some((f.clone(), r));
            }
            // 2. Freeze the updater; for new-binaries, confirm by content.
            if let Err(e) = suspend_process(pid) {
                return fail(&mut updater_proc, e);
            }
            if spec.at == PauseAt::NewBinaries {
                let mut retries = 0u32;
                loop {
                    if binaries_match_to(&install_dir, to_manifest) {
                        info.hash_confirmed = true;
                        break;
                    }
                    if retries == 100 {
                        break;
                    }
                    retries += 1;
                    if let Err(e) = resume_process(pid) {
                        return fail(&mut updater_proc, e);
                    }
                    thread::sleep(Duration::from_millis(20));
                    if let Err(e) = suspend_process(pid) {
                        return fail(&mut updater_proc, e);
                    }
                }
                info.hash_retries = Some(retries);
            }
            let suspended_at = Instant::now();
            phase_at_launch = last_nonempty_line(&update_log).unwrap_or_else(|| "<no log yet>".to_string());

            if !spec.launches_stray() {
                // 3'. G12: --probe-open / --hold-at-trigger (done at the trigger,
                // above) replace the stray; with --no-stray (H4-run) there is none.
            } else {
                // 3. Launch the stray; wait up to 20 s for its stamp.
                // SR-D2: visible, or an exit that watches its session: the
                // session command (console in <run>/console-stray.txt).
                let session_end = spec.stray_exit.session_end();
                let stray_console = run_dir.join("console-stray.txt");
                let stray_before_names = crate::stray_session::session_names(&profile_dir);
                // SR-O15: an SR-D2 stray is followed across a Troubleshoot
                // Mode restart (`--startup-crashes` planted before its spawn).
                let mut stray_follow_pre = session_end.map(|_| crate::launch_tree::Follow::prepare(&profile_dir));
                let stray_start_sys = std::time::SystemTime::now();
                let stray_start = Instant::now();
                let spawned = if spec.stray_visible || session_end.is_some() {
                    crate::stray_session::stray_session_command(
                        &firefox, &install_dir, &profile_dir, spec.stray_visible, &stray_console,
                    )
                    .and_then(|mut c| c.spawn().map_err(|e| e.to_string()))
                    .map_err(|e| std::io::Error::new(
                        if firefox.exists() { std::io::ErrorKind::Other } else { std::io::ErrorKind::NotFound },
                        e,
                    ))
                } else {
                    stray_command(&firefox, &install_dir, &profile_dir).spawn()
                };
                let mut ff = match spawned {
                    Ok(ff) => Some(ff),
                    // H6-run (M19): firefox.exe absent at the pause (moved to
                    // its backup by a precomplete REMOVEFILE, add not committed):
                    // recorded, and the update goes on without a stray.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && !firefox.exists() => {
                        println!("    pause: firefox.exe absent, no stray started ({e})");
                        info.stray_start_error = Some(format!("firefox.exe absent: {e}"));
                        None
                    }
                    Err(e) => {
                        let _ = resume_process(pid);
                        return fail(&mut updater_proc, format!("start stray firefox.exe: {e}"));
                    }
                };
                if let Some(ff) = ff.as_mut() {
                    if let Some(w) = cb_slot.as_ref() {
                        w.set_stray(ff.id());
                    }
                    let stray_follow = stray_follow_pre.take().map(|pre| {
                        crate::launch_tree::Follow::new(pre, ff.id(), &install_dir, stray_start, stray_start_sys, spec.stray_visible)
                    });
                    watch = StampWatch::new(&profile_dir, &update_log);
                    let stamp_deadline = Instant::now() + Duration::from_secs(20);
                    loop {
                        // SR-D1: a new stamp (a seeded profile already has FROM's).
                        if let Some(st) = watch.new_stamp() {
                            watch.poll_tagged(" [updater suspended]");
                            info.stamp_ms = Some(watch.stray_start.elapsed().as_millis() as u64);
                            info.stamp = Some(st);
                            break;
                        }
                        if let Ok(Some(status)) = ff.try_wait() {
                            info.stray_exited = Some(status.code().unwrap_or(-1));
                            // A stamp written just before the exit.
                            if let Some(st) = watch.new_stamp() {
                                watch.poll_tagged(" [updater suspended]");
                                info.stamp_ms = Some(watch.stray_start.elapsed().as_millis() as u64);
                                info.stamp = Some(st);
                            }
                            break;
                        }
                        if Instant::now() >= stamp_deadline {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }

                    // 4. --stray-exit kill: kill it before the updater resumes.
                    if spec.stray_exit == StrayExit::Kill {
                        kill_tree(ff.id());
                        let _ = ff.wait();
                        crashreporter_found |= kill_firefox_in(&install_dir);
                        thread::sleep(Duration::from_millis(500));
                    }
                    // 4'. SR-D2: kill-after-write / close once it wrote its session.
                    if let (Some(end), Some(follow)) = (session_end, stray_follow) {
                        let ss = crate::stray_session::end_stray(
                            ff, follow, &install_dir, &profile_dir, end, spec.stray_visible,
                            stray_start, stray_start_sys, &stray_console, &stray_before_names,
                        );
                        println!("    {}", ss.summary());
                        info.stray_session = Some(ss);
                        crashreporter_found |= kill_firefox_in(&install_dir);
                        thread::sleep(Duration::from_millis(500));
                    }
                    info.stray_alive_at_resume = matches!(ff.try_wait(), Ok(None));
                }
                stray = ff;
            }

            // 5. Release the blocked commit (commit:FILE), then resume; only
            // now does the updater timeout start.
            if let Some(o) = oplock.as_mut() {
                info.commit_release = Some(if spec.hold_draft {
                    match o.ack_keep() {
                        Ok(()) => format!("{} kept open (--hold-draft): the commit rename fails", o.rel),
                        Err(e) => format!("ack FAILED ({e}); handle kept open"),
                    }
                } else {
                    let r = o.rel.clone();
                    oplock = None;
                    format!("{r} closed: the commit proceeds")
                });
            }
            info.suspended_ms = suspended_at.elapsed().as_millis() as u64;
            if let Err(e) = resume_process(pid) {
                if let Some(mut ff) = stray {
                    kill_tree(ff.id());
                    let _ = ff.wait();
                }
                return fail(&mut updater_proc, e);
            }
        } else {
            phase_at_launch = match (&spec.at, &oplock, &arm_error) {
                (PauseAt::Commit(_), None, Some(e)) => format!("<--pause-at trigger not reached; oplock never armed: {e}>"),
                _ => "<--pause-at trigger not reached; no stray launched>".to_string(),
            };
        }

        // 6. Existing teardown.
        let exit = watch.wait_updater(&mut updater_proc, updater_timeout)
            .unwrap_or_else(|| {
                let _ = updater_proc.kill();
                -1
            });
        drop(held);
        drop(oplock);
        watch.hold(Duration::from_millis(1500));
        settle_callback(cb_slot);
        if let Some(mut ff) = stray {
            kill_tree(ff.id());
            let _ = ff.wait();
        }
        end_stray_before(&mut sb_proc, &mut sb_info);
        crashreporter_found |= kill_firefox_in(&install_dir);
        cleanup_firefox_registrations(&install_dir);
        thread::sleep(Duration::from_millis(800));
        if simulate_removefile {
            removefile_rollback(&install_dir);
        }
        let mut o = finish_classify(
            from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit,
            phase_at_launch, crashreporter_found,
            custom_updater.is_some(), force_fail, expected, watch.seen,
        )?;
        o.hold = hold.map(str::to_string);
        o.pause = Some(info);
        o.stray_before = finish_stray_before(sb_info, &update_log);
        return Ok(o);
    }

    // Adaptive mode: wait for EXECUTE, start disk I/O contention to slow
    // the updater (extending the window where Firefox has dependentlibs.list
    // open), then launch Firefox once key DLLs have been patched so it
    // loads the NEW versions via LoadLibrary.
    if launch_delay_ms == 0 {
        loop {
            match updater_proc.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => return Err(format!("poll updater: {e}")),
            }
            if let Some(line) = last_nonempty_line(&update_log) {
                if line.contains("EXECUTE ") {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        let thrash_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thrash_dir = run_dir.to_path_buf();
        let thrash_handles: Vec<_> = (0..4)
            .map(|i| {
                let stop = thrash_stop.clone();
                let dir = thrash_dir.clone();
                thread::spawn(move || disk_thrash(i, &dir, &stop))
            })
            .collect();

        let launch_target = launch_during.unwrap_or("dxcompiler.dll");
        loop {
            match updater_proc.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {}
                Err(e) => {
                    thrash_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    for h in thrash_handles { let _ = h.join(); }
                    return Err(format!("poll updater: {e}"));
                }
            }
            let patched = install_dir.join(format!("{launch_target}.moz-backup")).exists()
                && install_dir.join(launch_target).exists();
            if patched {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        let phase_at_launch = last_nonempty_line(&update_log)
            .unwrap_or_else(|| "<no log yet>".to_string());

        let spawned = stray_command(&firefox, &install_dir, &profile_dir).spawn();
        let mut watch = StampWatch::new(&profile_dir, &update_log);
        watch.set_stray(spawned);

        let updater_timeout = if windbgx { Duration::from_secs(3600) } else { Duration::from_secs(120) };
        let exit = watch.wait_updater(&mut updater_proc, updater_timeout)
            .unwrap_or_else(|| {
                let _ = updater_proc.kill();
                -1
            });

        drop(held);
        thrash_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for h in thrash_handles {
            let _ = h.join();
        }

        watch.hold(Duration::from_millis(1500));
        settle_callback(cb_slot);
        let stray = watch.end_stray();
        let crashreporter_found = kill_firefox_in(&install_dir);
        cleanup_firefox_registrations(&install_dir);
        thread::sleep(Duration::from_millis(800));

        if simulate_removefile {
            removefile_rollback(&install_dir);
        }

        let mut o = finish_classify(
            from_manifest,
            to_manifest,
            &install_dir,
            &patch_dir,
            run_dir,
            exit,
            phase_at_launch,
            crashreporter_found,
            custom_updater.is_some(),
            force_fail,
            expected,
            watch.seen,
        )?;
        o.hold = hold.map(str::to_string);
        o.stray = stray;
        return Ok(o);
    }

    loop {
        if start.elapsed() >= Duration::from_millis(launch_delay_ms) {
            break;
        }
        match updater_proc.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("poll updater: {e}")),
        }
    }

    let phase_at_launch = last_nonempty_line(&update_log)
        .unwrap_or_else(|| "<no log yet>".to_string());

    let spawned = stray_command(&firefox, &install_dir, &profile_dir).spawn();
    let mut watch = StampWatch::new(&profile_dir, &update_log);
    watch.set_stray(spawned);

    let updater_timeout = if windbgx { Duration::from_secs(3600) } else { Duration::from_secs(60) };
    let exit = watch.wait_updater(&mut updater_proc, updater_timeout)
        .unwrap_or_else(|| {
            let _ = updater_proc.kill();
            -1
        });
    drop(held);

    watch.hold(Duration::from_millis(1500));
    settle_callback(cb_slot);
    let stray = watch.end_stray();
    let crashreporter_found = kill_firefox_in(&install_dir);
    cleanup_firefox_registrations(&install_dir);
    thread::sleep(Duration::from_millis(800));

    if simulate_removefile {
        removefile_rollback(&install_dir);
    }

    let mut o = finish_classify(
        from_manifest,
        to_manifest,
        &install_dir,
        &patch_dir,
        run_dir,
        exit,
        phase_at_launch,
        crashreporter_found,
        custom_updater.is_some(),
        force_fail,
        expected,
        watch.seen,
    )?;
    o.hold = hold.map(str::to_string);
    o.stray = stray;
    Ok(o)
}

/// `--staged` (G10): run the staging call, save its `update.log` /
/// `update.status` to `run_dir\stage\`, classify `install\updated\`, and if
/// staging wrote `applied`, run the replace request (with the callback args,
/// as Firefox's restart does), then tear down the callback. `held` (the
/// `--block-draft` handle) is released when staging exits. Both calls run
/// with `run_dir` as the working directory, not the install (the replace
/// renames the install directory; the updater also chdirs to System32).
/// Returns (info, exit code of the last call, crashreporter seen).
fn run_staged(
    install_dir: &Path,
    patch_dir: &Path,
    run_dir: &Path,
    updater: &Path,
    firefox: &Path,
    callback: Option<CallbackProfile>,
    held: Vec<HeldFile>,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    ignore: &[&str],
) -> Result<(StagedInfo, i32, bool), String> {
    let updated = install_dir.join("updated");
    let base_args = |pid: &str| -> Vec<String> {
        vec![
            "3".to_string(),
            patch_dir.to_string_lossy().into_owned(),
            install_dir.to_string_lossy().into_owned(),
            updated.to_string_lossy().into_owned(),
            "first".to_string(),
            pid.to_string(),
        ]
    };
    let cmdline = |args: &[String]| format!("{} {}", updater.display(), args.join(" "));
    let run = |args: &[String], timeout: Duration| -> Result<(i32, u64), String> {
        let start = Instant::now();
        let mut proc = Command::new(updater)
            .current_dir(run_dir)
            .args(args)
            .env("MOZ_NO_REMOTE", "1")
            .spawn()
            .map_err(|e| format!("start {}: {e}", updater.display()))?;
        let exit = wait_with_timeout(&mut proc, timeout).unwrap_or_else(|| {
            let _ = proc.kill();
            let _ = proc.wait();
            -1
        });
        Ok((exit, start.elapsed().as_millis() as u64))
    };
    let read_status = || {
        fs::read_to_string(patch_dir.join("update.status"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "<missing>".to_string())
    };

    // 1. Staging (Firefox: restart = false -> pid "-1", argc 7, no callback).
    let stage_args = base_args("-1");
    println!("    staged: staging into install\\updated\\ ...");
    let (stage_exit, stage_ms) = run(&stage_args, Duration::from_secs(300))?;
    drop(held);
    let stage_status = read_status();
    println!("    staged: staging exit={stage_exit} status={stage_status} ({stage_ms} ms)");
    let stage_dir = run_dir.join("stage");
    fs::create_dir_all(&stage_dir).map_err(|e| format!("create {}: {e}", stage_dir.display()))?;
    for f in ["update.log", "update.status"] {
        let _ = fs::copy(patch_dir.join(f), stage_dir.join(f));
    }

    let (staged_verdict, staged_counts, staged_off, staged_backups, staged_drafts) = if updated.is_dir() {
        let r = from_manifest.classify(to_manifest, &updated, false, ignore)?;
        let backups = find_backups(&updated)?;
        let drafts = find_drafts(&updated)?;
        let verdict = if r.is_clean_updated() && backups.is_empty() && drafts.is_empty() {
            "STAGED (every file at TO, no residue)"
        } else if r.is_clean_updated() {
            "STAGED-DIRTY (every file at TO, with residue)"
        } else if r.is_clean_rolledback() {
            "NOT STAGED (every file at FROM)"
        } else {
            "STAGED-MIXED (not uniformly TO)"
        };
        let mut off: Vec<String> = Vec::new();
        off.extend(r.stale.iter().map(|f| format!("{f} (at FROM)")));
        off.extend(r.corrupt.iter().map(|f| format!("{f} (matches neither)")));
        off.extend(r.destroyed.iter().map(|f| format!("{f} (missing)")));
        let counts = (r.updated.len() + r.unchanged.len(), r.stale.len(), r.corrupt.len(), r.destroyed.len());
        (verdict.to_string(), Some(counts), off, backups, drafts)
    } else {
        ("install\\updated\\ absent".to_string(), None, Vec::new(), Vec::new(), Vec::new())
    };

    let mut info = StagedInfo {
        stage_cmd: cmdline(&stage_args),
        stage_exit,
        stage_status: stage_status.clone(),
        stage_ms,
        staged_verdict,
        staged_counts,
        staged_off,
        staged_backups,
        staged_drafts,
        replace: None,
        bak_left: false,
        updated_left: false,
        replace_last_log: None,
    };
    if !stage_status.starts_with("applied") {
        let crashreporter_found = kill_firefox_in(install_dir);
        return Ok((info, stage_exit, crashreporter_found));
    }

    // 2. The replace request (Firefox: restart = true, isStaged = true ->
    // "<pid>/replace" + callback). The harness is not the caller Firefox, so
    // the pid part is 0 (NS_tatoi("0/replace") = 0: no wait), like the
    // non-staged calls' wait-pid 0.
    let mut replace_args = base_args("0/replace");
    if let Some(mode) = callback {
        push_callback_args(&mut replace_args, install_dir, firefox, run_dir, mode)?;
    }
    println!("    staged: replace request ...");
    let (replace_exit, replace_ms) = run(&replace_args, Duration::from_secs(120))?;
    let replace_status = read_status();
    println!("    staged: replace exit={replace_exit} status={replace_status} ({replace_ms} ms)");
    // Let the callback start (as the sweep's post-exit hold), then tear down.
    thread::sleep(Duration::from_millis(1500));
    let crashreporter_found = kill_firefox_in(install_dir);
    cleanup_firefox_registrations(install_dir);
    thread::sleep(Duration::from_millis(800));
    let mut bak = install_dir.as_os_str().to_os_string();
    bak.push(".bak");
    info.bak_left = Path::new(&bak).exists();
    info.updated_left = updated.exists();
    info.replace_last_log = last_nonempty_line(&patch_dir.join("update.log"));
    info.replace = Some((cmdline(&replace_args), replace_exit, replace_status, replace_ms));
    Ok((info, replace_exit, crashreporter_found))
}

/// Tree state from a content report and the residue, plus whether an
/// `UpdatedDirty` tree's only residue is `tobedeleted\updater.exe`.
fn derive_tree_state(
    report: &TreeReport,
    backups: &[String],
    tobedeleted: bool,
    install_dir: &Path,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
) -> (TreeState, bool) {
    let tree_state = if report.is_damaged() {
        TreeState::Damaged
    } else if report.is_clean_rolledback() {
        TreeState::RollbackOk
    } else if backups.is_empty() && !tobedeleted {
        TreeState::Updated
    } else {
        TreeState::UpdatedDirty
    };
    let dirt_only_updater = tree_state == TreeState::UpdatedDirty
        && backups.is_empty()
        && tobedeleted_is_only_updater(&install_dir.join("tobedeleted"), from_manifest, to_manifest);
    (tree_state, dirt_only_updater)
}

/// `--corrupt-source`: move each file still holding its injected content
/// from matches-neither to `injected` (judged at-FROM), and re-derive the
/// tree state and the profile verdict from the corrected report.
fn apply_injected(
    o: &mut Outcome,
    injections: &Injections,
    run_dir: &Path,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    expected: &ExpectedStamps,
) -> Result<(), String> {
    let install_dir = install_path(run_dir);
    if !o.report.mark_injected(&install_dir, &injections.injected_hashes())? {
        return Ok(());
    }
    let (tree_state, dirt_only_updater) =
        derive_tree_state(&o.report, &o.backups, o.tobedeleted, &install_dir, from_manifest, to_manifest);
    o.tree_state = tree_state;
    o.dirt_only_updater = dirt_only_updater;
    o.profile = ProfileReport::build(&run_dir.join("ffprofile"), &o.report, expected);
    Ok(())
}

fn finish_classify(
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    install_dir: &Path,
    patch_dir: &Path,
    run_dir: &Path,
    exit: i32,
    phase_at_launch: String,
    crashreporter_found: bool,
    custom_updater: bool,
    force_fail: bool,
    expected: &ExpectedStamps,
    stamp_seen: Option<(u64, String)>,
) -> Result<Outcome, String> {
    // H1: update_telemetry.json is written by 157+ updaters after a success
    // (bug 2063316). The classifier only judges the reference trees' paths, so
    // these names are listed for clarity (and in case a MAR ever ships them).
    let mut ignore_vec: Vec<&str> = vec!["update_telemetry.json"];
    if custom_updater { ignore_vec.push("updater-custom.exe"); }
    if force_fail { ignore_vec.push("WILLFAIL"); }
    let ignore: &[&str] = &ignore_vec;
    let status = fs::read_to_string(patch_dir.join("update.status"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "<missing>".to_string());

    if let Ok(log) = fs::read(patch_dir.join("update.log")) {
        let _ = fs::write(run_dir.join("update.log"), log);
    }
    let log_scan = crate::logscan::scan_file(&patch_dir.join("update.log")).unwrap_or_default();

    let report = from_manifest.classify(to_manifest, install_dir, false, ignore)?;
    let backups = find_backups(install_dir)?;
    let drafts = find_drafts(install_dir)?;
    let tobedeleted = install_dir.join("tobedeleted").exists();

    let (tree_state, dirt_only_updater) =
        derive_tree_state(&report, &backups, tobedeleted, install_dir, from_manifest, to_manifest);

    let profile = ProfileReport::build(&run_dir.join("ffprofile"), &report, expected);
    let (stamp_elapsed_ms, phase_at_stamp) = match stamp_seen {
        Some((ms, line)) => (Some(ms), Some(line)),
        None => (None, None),
    };

    Ok(Outcome {
        tree_state,
        status,
        exit,
        report,
        backups,
        drafts,
        tobedeleted,
        dirt_only_updater,
        phase_at_launch,
        crashreporter_found,
        profile,
        phase_at_stamp,
        stamp_elapsed_ms,
        relaunch: None,
        relaunch_control: None,
        hold: None,
        pause: None,
        injections: None,
        log_scan,
        kill: None,
        staged: None,
        stray_before: None,
        scanner: None,
        callback: None,
        fill: None,
        stray: None,
    })
}

/// `--pause-at` trigger check (polled every ~1 ms while the updater runs).
fn pause_trigger(at: &PauseAt, install_dir: &Path, to_manifest: &Manifest) -> bool {
    match at {
        PauseAt::NewBinaries => NEW_BINARIES.iter().all(|f| {
            let want = to_manifest.files.get(*f).map(|h| h.size);
            fs::metadata(install_dir.join(f)).ok().map(|m| m.len()) == want && want.is_some()
        }),
        PauseAt::File(f) => {
            let p = install_dir.join(f.replace('/', "\\"));
            let mut backup = p.clone().into_os_string();
            backup.push(".moz-backup");
            Path::new(&backup).exists() && p.exists()
        }
        // Signalled by the oplock break, not polled on disk.
        PauseAt::Commit(_) => false,
    }
}

/// `commit:FILE`: `FILE.moz-draft` exists with FILE's TO size (DRAFT wrote it).
fn draft_complete(install_dir: &Path, file: &str, to_manifest: &Manifest) -> bool {
    let want = to_manifest.files.get(&file.replace('/', "\\")).map(|h| h.size);
    let draft = install_dir.join(format!("{}.moz-draft", file.replace('/', "\\")));
    want.is_some() && fs::metadata(draft).ok().map(|m| m.len()) == want
}

/// The files `--pause-at new-binaries` waits for.
pub const NEW_BINARIES: [&str; 2] = ["firefox.exe", "xul.dll"];

/// `firefox.exe` and `xul.dll` on disk hash to the TO reference (a file the
/// suspended updater still holds without read sharing counts as no match).
fn binaries_match_to(install_dir: &Path, to_manifest: &Manifest) -> bool {
    NEW_BINARIES.iter().all(|f| {
        let want = to_manifest.files.get(*f);
        want.is_some() && crate::manifest::hash_file(&install_dir.join(f)).ok().as_ref() == want
    })
}

/// True if `dir` holds exactly one entry, a file whose content is the FROM
/// or TO `updater.exe` (the updater renames it to `moz<guid>`, so match by content).
fn tobedeleted_is_only_updater(dir: &Path, from_manifest: &Manifest, to_manifest: &Manifest) -> bool {
    let entries: Vec<_> = match fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(_) => return false,
    };
    if entries.len() != 1 || !entries[0].file_type().is_ok_and(|t| t.is_file()) {
        return false;
    }
    let Ok(h) = crate::manifest::hash_file(&entries[0].path()) else { return false };
    [from_manifest, to_manifest].iter().any(|m| m.files.get("updater.exe") == Some(&h))
}

fn disk_thrash(id: u32, dir: &Path, stop: &std::sync::atomic::AtomicBool) {
    use std::io::Write;

    let path = dir.join(format!("thrash-{id}.tmp"));
    let buf = vec![0xABu8; 1024 * 1024]; // 1 MB
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            for _ in 0..8 {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let _ = f.write_all(&buf);
                let _ = f.flush();
                let _ = f.sync_all();
            }
        }
    }
    let _ = fs::remove_file(&path);
}

const LOCK_TARGETS: &[&str] = &[
    "xul.dll",
    "nss3.dll",
    "mozglue.dll",
    "lgpllibs.dll",
    "gkcodecs.dll",
    "firefox.exe",
];

/// Hold files open directly (no Firefox) to isolate the file-lock mechanism
/// from Firefox startup timing.
pub fn lock_during_update(
    install_base: &Path,
    from_manifest: &Manifest,
    to_manifest: &Manifest,
    mar_file: &Path,
    run_dir: &Path,
    simulate_removefile: bool,
    windbgx: bool,
    custom_updater: Option<&Path>,
    force_fail: bool,
    expected: &ExpectedStamps,
) -> Result<Outcome, String> {
    use windows_sys::Win32::Foundation::HANDLE;

    let install_dir = run_dir.join("install");
    let patch_dir = run_dir.join("patch");

    if run_dir.exists() {
        fs::remove_dir_all(run_dir).map_err(|e| format!("clean {}: {e}", run_dir.display()))?;
    }
    copy_tree(install_base, &install_dir)?;

    if let Some(src) = custom_updater {
        let dst = install_dir.join("updater-custom.exe");
        fs::copy(src, &dst).map_err(|e| format!("copy custom updater to {}: {e}", dst.display()))?;
        println!("    installed custom updater as updater-custom.exe");
    }

    if force_fail {
        fs::write(install_dir.join("WILLFAIL"), b"")
            .map_err(|e| format!("write WILLFAIL: {e}"))?;
    }

    fs::create_dir_all(&patch_dir).map_err(|e| format!("create patch dir: {e}"))?;
    fs::copy(mar_file, patch_dir.join("update.mar")).map_err(|e| format!("stage update.mar: {e}"))?;
    fs::write(patch_dir.join("update.status"), b"pending")
        .map_err(|e| format!("write update.status: {e}"))?;
    fs::create_dir_all(install_dir.join("updating")).map_err(|e| format!("create updating\\: {e}"))?;

    let updater = if custom_updater.is_some() {
        install_dir.join("updater-custom.exe")
    } else {
        install_dir.join("updater.exe")
    };
    if !updater.exists() {
        return Err(format!("updater.exe not found: {}", updater.display()));
    }

    let deplibs_path = install_dir.join("dependentlibs.list");
    let deplibs_handle = open_no_share_delete(&deplibs_path)?;
    println!("    locked: dependentlibs.list (handle held, blocking rename)");

    if simulate_removefile {
        let deplibs_backup = install_dir.join("dependentlibs.list.moz-backup");
        match fs::rename(&deplibs_path, &deplibs_backup) {
            Ok(()) => {
                println!("    REMOVEFILE dependentlibs.list: renamed to .moz-backup");
            }
            Err(e) => {
                println!("    REMOVEFILE dependentlibs.list: rename blocked ({e})");
                println!("    simulated update failure");
                close_handles(deplibs_handle, &[]);
                thread::sleep(Duration::from_millis(500));
                return finish_classify(
                    from_manifest, to_manifest, &install_dir, &patch_dir, run_dir,
                    1, "simulated REMOVEFILE failure".to_string(), false,
                    custom_updater.is_some(), force_fail, expected, None,
                );
            }
        }
    }

    let updater_args = [
        "3",
        &patch_dir.to_string_lossy(),
        &install_dir.to_string_lossy(),
        &install_dir.to_string_lossy(),
        "first",
        "0",
    ];
    let mut updater_proc = if windbgx {
        let mut cmd = Command::new("WinDbgX.exe");
        cmd.current_dir(&install_dir)
            .arg(&updater)
            .args(updater_args);
        println!("    launching updater.exe under WinDbgX (timeout extended to 1h)");
        cmd.spawn().map_err(|e| format!("start WinDbgX.exe: {e}"))?
    } else {
        Command::new(&updater)
            .current_dir(&install_dir)
            .args(updater_args)
            .spawn()
            .map_err(|e| format!("start updater.exe: {e}"))?
    };

    let update_log = patch_dir.join("update.log");
    let mut dll_handles: Vec<(String, HANDLE)> = Vec::new();
    let mut locked_targets: std::collections::HashSet<String> = std::collections::HashSet::new();

    let lock_timeout = if windbgx { Duration::from_secs(3600) } else { Duration::from_secs(120) };
    let start = Instant::now();
    loop {
        if start.elapsed() > lock_timeout {
            break;
        }
        match updater_proc.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => {
                close_handles(deplibs_handle, &dll_handles);
                return Err(format!("poll updater: {e}"));
            }
        }

        for &target in LOCK_TARGETS {
            if locked_targets.contains(target) {
                continue;
            }
            let backup = install_dir.join(format!("{target}.moz-backup"));
            let target_path = install_dir.join(target);
            if backup.exists() && target_path.exists() {
                match open_no_share_delete(&target_path) {
                    Ok(h) => {
                        println!("    locked: {target} (new version, blocking rollback delete)");
                        dll_handles.push((target.to_string(), h));
                        locked_targets.insert(target.to_string());
                    }
                    Err(e) => {
                        println!("    warning: could not lock {target}: {e}");
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(1));
    }

    let phase_at_launch = last_nonempty_line(&update_log)
        .unwrap_or_else(|| "<no log yet>".to_string());

    let updater_timeout = if windbgx { Duration::from_secs(3600) } else { Duration::from_secs(60) };
    let exit = wait_with_timeout(&mut updater_proc, updater_timeout)
        .unwrap_or_else(|| {
            let _ = updater_proc.kill();
            -1
        });

    println!("    releasing {} file locks", 1 + dll_handles.len());
    close_handles(deplibs_handle, &dll_handles);
    thread::sleep(Duration::from_millis(500));

    if simulate_removefile {
        removefile_rollback(&install_dir);
    }

    finish_classify(from_manifest, to_manifest, &install_dir, &patch_dir, run_dir, exit, phase_at_launch, false, custom_updater.is_some(), force_fail, expected, None)
}

/// Open `path` with `FILE_SHARE_READ | FILE_SHARE_WRITE` only (no
/// `FILE_SHARE_DELETE`), which matches `fopen("r")` on Windows: the file can
/// still be read, but rename and delete fail (err 13 in the updater), exactly
/// like the stray Firefox holding `dependentlibs.list` in `work-bkp/`.
fn open_no_share_delete(path: &Path) -> Result<windows_sys::Win32::Foundation::HANDLE, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut() as _,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(format!(
            "CreateFileW failed for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ))
    } else {
        Ok(h)
    }
}

/// `--hold <FILE>`: an install file held open with [`open_no_share_delete`]
/// for the updater's lifetime, so its backup rename fails and the stock
/// signed updater rolls back. Closed on drop.
pub struct HeldFile {
    rel: String,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

impl HeldFile {
    pub fn open(install_dir: &Path, rel: &str, flag: &str) -> Result<Self, String> {
        let handle = open_no_share_delete(&install_dir.join(rel.replace('/', "\\")))
            .map_err(|e| format!("{flag} {rel}: {e}"))?;
        println!("    hold: {rel} opened without FILE_SHARE_DELETE (blocks its rename)");
        Ok(HeldFile { rel: rel.to_string(), handle })
    }
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
        println!("    hold: {} released", self.rel);
    }
}

/// `--pause-at commit:FILE`: a read+handle-caching oplock on `FILE.moz-draft`
/// (also used on `FILE.moz-backup` by `--kill-at-discard`, see `arm_backup`),
/// opened without `FILE_SHARE_DELETE`. The updater's commit rename opens the
/// draft for DELETE access, which conflicts with this handle, so the filesystem
/// breaks the handle-caching oplock and blocks the updater's open until the
/// break is acknowledged. Closing the handle lets the rename proceed;
/// acknowledging while keeping it open makes the rename fail (sharing
/// violation, err 13 -> `failed: 7`).
pub struct DraftOplock {
    rel: String,
    handle: windows_sys::Win32::Foundation::HANDLE,
    event: windows_sys::Win32::Foundation::HANDLE,
    // Boxed: the kernel writes to them until the request completes.
    ov: Box<windows_sys::Win32::System::IO::OVERLAPPED>,
    out: Box<windows_sys::Win32::System::Ioctl::REQUEST_OPLOCK_OUTPUT_BUFFER>,
    pending: bool,
}

impl DraftOplock {
    fn arm(install_dir: &Path, file: &str) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::GENERIC_READ;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let o = Self::open_and_request(install_dir, format!("{file}.moz-draft"), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE)
            .map_err(|e| format!("--pause-at commit:{file}: {e} (a post-fix updater writes the draft in DRAFT)"))?;
        println!("    pause: RH oplock armed on {} (after DRAFT)", o.rel);
        Ok(o)
    }

    /// `--kill-at-discard FILE` (G7): an RH oplock on `FILE.moz-backup`,
    /// opened with `FILE_READ_ATTRIBUTES` only and full sharing. Attribute-only
    /// access is not share-checked, so the open succeeds even while the
    /// updater's callback lock (`DELETE | GENERIC_WRITE`, no `FILE_SHARE_READ`)
    /// follows `firefox.exe` to `firefox.exe.moz-backup`. `backup_discard`'s
    /// `DeleteFileW` does not conflict with this handle, but setting the
    /// delete disposition breaks the handle-caching oplock and blocks until the
    /// break is acknowledged (checked with a standalone probe in G7, with and
    /// without a callback-lock-like handle).
    fn arm_backup(install_dir: &Path, file: &str) -> Result<Self, String> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        Self::open_and_request(
            install_dir,
            format!("{file}.moz-backup"),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        )
    }

    /// Open install-relative `rel` (overlapped) and request an RH oplock on it.
    fn open_and_request(install_dir: &Path, rel: String, access: u32, share: u32) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING};
        use windows_sys::Win32::System::Ioctl::{
            OPLOCK_LEVEL_CACHE_HANDLE, OPLOCK_LEVEL_CACHE_READ, REQUEST_OPLOCK_INPUT_FLAG_REQUEST,
        };
        use windows_sys::Win32::System::Threading::CreateEventW;
        let path = install_dir.join(rel.replace('/', "\\"));
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut() as _,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!("open {}: {}", path.display(), std::io::Error::last_os_error()));
        }
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        let mut o = DraftOplock {
            rel,
            handle,
            event,
            ov: Box::new(unsafe { std::mem::zeroed() }),
            out: Box::new(unsafe { std::mem::zeroed() }),
            pending: false,
        };
        o.request(OPLOCK_LEVEL_CACHE_READ | OPLOCK_LEVEL_CACHE_HANDLE, REQUEST_OPLOCK_INPUT_FLAG_REQUEST)
            .map_err(|e| format!("oplock request on {}: {e}", o.rel))?;
        Ok(o)
    }

    /// Issue FSCTL_REQUEST_OPLOCK; Ok means the request is pending (granted).
    fn request(&mut self, level: u32, flags: u32) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_IO_PENDING};
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            FSCTL_REQUEST_OPLOCK, REQUEST_OPLOCK_CURRENT_VERSION, REQUEST_OPLOCK_INPUT_BUFFER,
            REQUEST_OPLOCK_OUTPUT_BUFFER,
        };
        let input = REQUEST_OPLOCK_INPUT_BUFFER {
            StructureVersion: REQUEST_OPLOCK_CURRENT_VERSION as u16,
            StructureLength: std::mem::size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u16,
            RequestedOplockLevel: level,
            Flags: flags,
        };
        *self.ov = unsafe { std::mem::zeroed() };
        self.ov.hEvent = self.event;
        *self.out = unsafe { std::mem::zeroed() };
        self.out.StructureVersion = REQUEST_OPLOCK_CURRENT_VERSION as u16;
        self.out.StructureLength = std::mem::size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u16;
        unsafe { windows_sys::Win32::System::Threading::ResetEvent(self.event) };
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_REQUEST_OPLOCK,
                &input as *const _ as *const _,
                std::mem::size_of::<REQUEST_OPLOCK_INPUT_BUFFER>() as u32,
                &mut *self.out as *mut _ as *mut _,
                std::mem::size_of::<REQUEST_OPLOCK_OUTPUT_BUFFER>() as u32,
                std::ptr::null_mut(),
                &mut *self.ov,
            )
        };
        if ok == 0 && unsafe { GetLastError() } == ERROR_IO_PENDING {
            self.pending = true;
            Ok(())
        } else if ok != 0 {
            Err(format!("completed at once (not granted), new level {}", self.out.NewOplockLevel))
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }

    /// The oplock broke: someone (the updater's commit) is blocked on it.
    fn broken(&self) -> bool {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        self.pending && unsafe { WaitForSingleObject(self.event, 0) } == 0
    }

    /// Acknowledge the break down to read caching, keeping the handle open.
    fn ack_keep(&mut self) -> Result<(), String> {
        use windows_sys::Win32::System::Ioctl::{OPLOCK_LEVEL_CACHE_READ, REQUEST_OPLOCK_INPUT_FLAG_ACK};
        self.pending = false;
        let level = self.out.NewOplockLevel & OPLOCK_LEVEL_CACHE_READ;
        match self.request(level, REQUEST_OPLOCK_INPUT_FLAG_ACK) {
            Ok(()) => Ok(()),
            // An ack down to "no oplock" completes at once.
            Err(_) if level == 0 => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for DraftOplock {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
        unsafe {
            if self.pending {
                if !self.broken() {
                    CancelIoEx(self.handle, &*self.ov);
                }
                let mut n = 0u32;
                GetOverlappedResult(self.handle, &*self.ov, &mut n, 1);
            }
            CloseHandle(self.handle);
            CloseHandle(self.event);
        }
        println!("    oplock: {} released", self.rel);
    }
}

fn close_handles(deplibs: windows_sys::Win32::Foundation::HANDLE, dlls: &[(String, windows_sys::Win32::Foundation::HANDLE)]) {
    use windows_sys::Win32::Foundation::CloseHandle;
    unsafe {
        CloseHandle(deplibs);
        for (_, h) in dlls {
            CloseHandle(*h);
        }
    }
}

fn removefile_rollback(install_dir: &Path) {
    let deplibs = install_dir.join("dependentlibs.list");
    let deplibs_backup = install_dir.join("dependentlibs.list.moz-backup");
    if deplibs_backup.exists() && !deplibs.exists() {
        match fs::rename(&deplibs_backup, &deplibs) {
            Ok(()) => println!("    REMOVEFILE rollback: restored dependentlibs.list"),
            Err(e) => println!("    warning: could not restore dependentlibs.list: {e}"),
        }
    }
}

pub enum StartupCheck {
    /// Firefox exited with this code.
    Exited(i32),
    /// Firefox was still running at timeout and had to be killed.
    StillRunning,
    /// SR-O10: a startup message box (e.g. "Platform version ... is not
    /// compatible", an exe/xul mismatch) was seen, closed, and Firefox then
    /// exited with this code without starting: `NO-START`. The box text.
    NoStart(i32, String),
    /// I2b-run: `firefox.exe` is not in the tree (nothing to launch).
    NoExe,
    /// I3-run: `firefox.exe` is there but Windows refused to start it (e.g.
    /// os error 14001, side-by-side configuration, when the CRT DLLs it
    /// imports are missing from the tree): the error message.
    SpawnFailed(String),
    /// SR-O15: the start restarted into automatic Troubleshoot Mode (the
    /// profile's startup-crash count, not the tree; headless, so the
    /// predicted restart is ended `launch_tree::HEADLESS_PROMPT_GRACE` after
    /// it): inconclusive about the tree. The detail.
    Troubleshoot(String),
}

pub fn verify_startup(install_dir: &Path, profile_dir: &Path) -> Result<StartupCheck, String> {
    let firefox = install_dir.join("firefox.exe");
    if !firefox.exists() {
        return Ok(StartupCheck::NoExe);
    }
    crate::crash_report::check_install(install_dir, "the startup-check tree")?; // SR-O24
    fs::create_dir_all(profile_dir).map_err(|e| format!("create profile dir: {e}"))?;
    write_harness_user_js(profile_dir)?;
    let _update_lock = crate::update_lock::hold(install_dir); // SR-O6
    // SR-O15: `--startup-crashes` planted; the restart prediction.
    let follow_pre = crate::launch_tree::Follow::prepare(profile_dir);
    let start_sys = std::time::SystemTime::now();
    let start = Instant::now();
    let mut proc = match firefox_command(&firefox, install_dir, profile_dir).spawn() {
        Ok(p) => p,
        Err(e) => return Ok(StartupCheck::SpawnFailed(e.to_string())),
    };
    let mut follow = crate::launch_tree::Follow::new(follow_pre, proc.id(), install_dir, start, start_sys, false);

    // A startup error (e.g. "Platform version ... is not compatible" for an
    // exe/xul mismatch) is a blocking MessageBoxW even under --headless: close
    // it so Firefox exits with its error code instead of looking "still running".
    let mut dialog: Option<String> = None;
    let exit = loop {
        let pids = follow.poll();
        if !follow.root_has_exited() {
            match proc.try_wait() {
                Ok(Some(status)) => follow.root_exited(Some(status.code().unwrap_or(-1))),
                Ok(None) => {}
                Err(_) => break None,
            }
        }
        if follow.done() {
            break Some(follow.exit_code().unwrap_or(-1));
        }
        if follow.headless_prompt_wait() {
            follow.end_headless_prompt();
            break None;
        }
        if start.elapsed() >= Duration::from_secs(30) {
            break None;
        }
        if let Some((hwnd, text)) = find_dialog_in(pids) {
            println!("  startup dialog (closed): {}", text.replace('\n', " | "));
            if dialog.is_none() {
                dialog = Some(text);
            }
            close_dialog(hwnd);
            thread::sleep(Duration::from_millis(400));
        }
        thread::sleep(Duration::from_millis(100));
    };
    let result = match (exit, no_start_box(dialog.iter())) {
        (Some(code), Some(text)) => StartupCheck::NoStart(code, text),
        (Some(code), None) => StartupCheck::Exited(code),
        (None, _) => {
            kill_tree(proc.id());
            follow.kill();
            let _ = proc.wait();
            StartupCheck::StillRunning
        }
    };
    let crashreporter = kill_firefox_in(install_dir);
    cleanup_firefox_registrations(install_dir);
    // A crash after a box is a crash (as in the relaunch verdicts).
    let result = match result {
        StartupCheck::NoStart(code, _) if crashreporter => StartupCheck::Exited(code),
        r => r,
    };
    // SR-O15: the restart followed; a Troubleshoot Mode restart is its own result.
    let follow = follow.finish(matches!(result, StartupCheck::NoStart(..)));
    if follow.notable() {
        print!("{}", follow.render());
    }
    let result = match (result, follow.troubleshoot()) {
        (StartupCheck::StillRunning | StartupCheck::Exited(0), Some(t)) if !crashreporter => StartupCheck::Troubleshoot(t),
        (r, _) => r,
    };
    Ok(result)
}

/// SR-O10, the `NO-START` rule shared by every launch path (`--verify`'s
/// `StartupCheck::NoStart`, `RelaunchVerdict::NoStart`, the session
/// launches' `StepVerdict::NoStart`, the `--callback-profile same`
/// callback): Firefox showed a startup message box other than the downgrade
/// lockout's (the platform-version check of `XREMain::XRE_mainInit`,
/// "Couldn't load XPCOM", ...: `Output(true, ...)` then `return 1` / `255`),
/// the harness closed it and Firefox exited by itself, with no
/// `crashreporter.exe` (and, visible, no browser window; each caller checks
/// its own conditions). Returns that box's text on one line (`|` for the
/// line breaks). A silent crash (G18's 0xC0000005, no box) stays `CRASHED`.
pub(crate) fn no_start_box<'a>(dialogs: impl IntoIterator<Item = &'a String>) -> Option<String> {
    dialogs
        .into_iter()
        .find(|d| !d.contains(LOCKOUT_MESSAGE))
        .map(|d| d.trim().replace("\r\n", "\n").replace('\n', " | "))
}

// --- relaunch on an existing profile (downgrade lockout detector) --------

/// Outcome of relaunching a tree on a profile left behind by an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelaunchVerdict {
    /// Exit 0, stamp unchanged, and (if stdout was captured) the headless
    /// "last used with a newer version" message: the downgrade lockout.
    Lockout,
    /// Still running at the timeout (killed): a normal startup.
    Started,
    /// Non-zero exit, or `crashreporter.exe` seen (and not `NoStart`).
    Crashed,
    /// SR-O10: a startup message box other than the lockout's (e.g. the
    /// platform-version check), closed, then an exit by itself before any
    /// browser window, no `crashreporter.exe` (`no_start_box`); the box text
    /// is `Relaunch.dialog`.
    NoStart,
    /// Any other exit (exit 0 with the stamp rewritten, or stdout without the message).
    Exited,
    /// I2b-run: `firefox.exe` is not in the tree (e.g. deleted by a pre-fix
    /// rollback, bug 1661556), so nothing was launched.
    NoExe,
    /// SR-O15 (SR-O7's verdict): the start restarted into automatic
    /// Troubleshoot Mode (too many startup crashes) and ended at its prompt
    /// (visible: closed = quit; headless: the predicted restart, ended
    /// `launch_tree::HEADLESS_PROMPT_GRACE` after it), or a requested
    /// Troubleshoot Mode prompt. Detail: `Relaunch.follow`.
    Troubleshoot,
}

impl RelaunchVerdict {
    pub fn label(self) -> &'static str {
        match self {
            RelaunchVerdict::Lockout => "LOCKOUT",
            RelaunchVerdict::Started => "STARTED",
            RelaunchVerdict::Crashed => "CRASHED",
            RelaunchVerdict::NoStart => "NO-START",
            RelaunchVerdict::Exited => "EXITED",
            RelaunchVerdict::NoExe => "NO-EXE",
            RelaunchVerdict::Troubleshoot => "TROUBLESHOOT",
        }
    }
}

pub struct Relaunch {
    pub verdict: RelaunchVerdict,
    /// Exit code, `None` if killed at the timeout.
    pub exit: Option<i32>,
    pub elapsed_ms: u64,
    /// Captured stdout followed by stderr (lossy UTF-8).
    pub stdout: String,
    /// Title and text of the first startup dialog seen (then closed), if any.
    pub dialog: Option<String>,
    pub stamp_before: Option<Stamp>,
    pub stamp_after: Option<Stamp>,
    pub crashreporter: bool,
    /// `--relaunch-visible` (G16, O5): run without `--headless`.
    pub visible: bool,
    /// Visible: the downgrade window, `class: title` plus its UI Automation
    /// text (then closed by the harness).
    pub window: Option<String>,
    /// Visible: every other visible Gecko top-level window seen (`class: title`).
    pub windows: Vec<String>,
    /// SR-F1 `--relaunch-click`: the downgrade window's button clicked
    /// through UI Automation instead of `WM_CLOSE`.
    pub click: Option<crate::uia::Click>,
    /// SR-O15: the launch followed across a Troubleshoot Mode restart
    /// (`launch_tree::Follow`: prediction, restart processes, prompt);
    /// `None` = nothing launched (`NoExe`).
    pub follow: Option<crate::launch_tree::FollowRecord>,
}

impl Relaunch {
    /// The verdict label, with the box text for `NO-START` (SR-O10).
    pub fn verdict_text(&self) -> String {
        match (self.verdict, no_start_box(self.dialog.iter())) {
            (RelaunchVerdict::NoStart, Some(t)) => format!("NO-START (message box: {t})"),
            (RelaunchVerdict::Troubleshoot, _) => match self.follow.as_ref().and_then(|f| f.troubleshoot()) {
                Some(t) => format!("TROUBLESHOOT ({t})"),
                None => "TROUBLESHOOT".to_string(),
            },
            (v, _) => v.label().to_string(),
        }
    }

    pub fn render(&self) -> String {
        let s = |st: &Option<Stamp>| st.as_ref().map(|s| s.to_string()).unwrap_or_else(|| "(none)".into());
        if self.verdict == RelaunchVerdict::NoExe {
            return format!(
                "relaunch: {} (firefox.exe is not in the tree, nothing launched)
  stamp: {}
",
                self.verdict.label(),
                s(&self.stamp_before)
            );
        }
        let exit = match self.exit {
            Some(c) => c.to_string(),
            None if self.follow.as_ref().is_some_and(|f| f.headless_ended) => {
                "killed at the invisible Troubleshoot Mode prompt".to_string()
            }
            None => "killed at timeout".to_string(),
        };
        let out = self.stdout.trim();
        let out = if out.is_empty() { "(nothing captured)".to_string() } else { out.replace('\n', "\n      ") };
        let ui = if self.visible {
            format!(
                "  window: {}\n{}  other windows: {}\n",
                self.window.as_deref().unwrap_or("(none)"),
                self.click.as_ref().map(|c| format!("  {}", c.render())).unwrap_or_default(),
                if self.windows.is_empty() { "(none)".to_string() } else { self.windows.join("; ") }
            )
        } else {
            String::new()
        };
        // SR-O15: the startup-crash prediction and the restart, when notable.
        let follow = self.follow.as_ref().filter(|f| f.notable()).map_or(String::new(), |f| f.render());
        format!(
            "relaunch{}: {} (exit {exit}, {} ms{})\n  stamp before: {}\n  stamp after:  {}\n  dialog: {}\n{ui}{follow}  output: {out}\n",
            if self.visible { " (visible, no --headless)" } else { "" },
            self.verdict_text(),
            self.elapsed_ms,
            if self.crashreporter { ", crashreporter.exe seen" } else { "" },
            s(&self.stamp_before),
            s(&self.stamp_after),
            self.dialog.as_deref().map_or("(none)".to_string(), |d| d.trim().replace("\r\n", "\n").replace('\n', " | ")),
        )
    }
}

const RELAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
/// `--callback-profile same`: longest wait for the callback after the updater.
const CALLBACK_SETTLE: Duration = Duration::from_secs(15);
pub(crate) const LOCKOUT_MESSAGE: &str = "last used with a newer version";
/// Title of the non-headless downgrade window (`profileDowngrade.xhtml`,
/// "You've launched an older version of Firefox"; the apostrophe is U+2019).
pub(crate) const DOWNGRADE_TITLE: &str = "launched an older version";
/// Launch with `DETACHED_PROCESS` so a Firefox that attaches to the parent
/// console cannot bypass the piped handles. Flip if B4 shows empty stdout.
const RELAUNCH_DETACHED: bool = false;

/// Relaunch `install_dir\firefox.exe` headless on `profile_dir` (left as is:
/// no `user.js` rewrite) and classify how it ends. Stdout/stderr are piped and
/// drained on reader threads. Always cleans up Firefox processes and startup
/// registrations under `install_dir` afterwards.
pub fn relaunch_on_profile(
    install_dir: &Path,
    profile_dir: &Path,
    extra_args: &[&str],
    timeout: Option<Duration>,
) -> Result<Relaunch, String> {
    relaunch_on_profile_ui(install_dir, profile_dir, extra_args, timeout, false)
}

/// `relaunch_on_profile`, optionally `visible` (G16, O5: `--relaunch-visible`):
/// no `--headless`, plus `--wait-for-browser` so the launcher process waits
/// for the browser (keeps the process tree and its exit code, as headless
/// does implicitly). The non-headless downgrade UI is a Gecko window
/// (`profileDowngrade.xhtml`), not a message box: it is found by class and
/// title, its text read through UI Automation, then closed (WM_CLOSE = the
/// dialog's cancel = "quit", never "Create New Profile"). SR-F1
/// `--relaunch-click <NAME>` (`uia::relaunch_click`): the named button is
/// invoked through UI Automation instead (recorded in `Relaunch.click`;
/// `WM_CLOSE` if that fails or the window stays 10 s).
pub fn relaunch_on_profile_ui(
    install_dir: &Path,
    profile_dir: &Path,
    extra_args: &[&str],
    timeout: Option<Duration>,
    visible: bool,
) -> Result<Relaunch, String> {
    use std::os::windows::process::CommandExt;
    use std::sync::mpsc;

    let timeout = timeout.unwrap_or(RELAUNCH_TIMEOUT);
    let firefox = install_dir.join("firefox.exe");
    let stamp_before = Stamp::read(profile_dir);
    if !firefox.exists() {
        let stamp_after = stamp_before.clone();
        return Ok(Relaunch {
            verdict: RelaunchVerdict::NoExe,
            exit: None,
            elapsed_ms: 0,
            stdout: String::new(),
            dialog: None,
            stamp_before,
            stamp_after,
            crashreporter: false,
            visible,
            window: None,
            windows: Vec::new(),
            click: None,
            follow: None,
        });
    }

    crate::crash_report::check_install(install_dir, "the relaunched tree")?; // SR-O24
    let _update_lock = crate::update_lock::hold(install_dir); // SR-O6
    ensure_glean_pref(profile_dir)?; // SR-O21 (also an older run's profile)
    // SR-O15: `--startup-crashes` planted, and what the start's startup-crash
    // check will read (stamp_before is read above, unchanged by the planting).
    let follow_pre = crate::launch_tree::Follow::prepare(profile_dir);
    let mut cmd = Command::new(&firefox);
    cmd.current_dir(install_dir)
        .arg(if visible { "--wait-for-browser" } else { "--headless" })
        .args(["--new-instance", "--profile", &profile_dir.to_string_lossy()])
        .args(extra_args)
        .env("MOZ_NO_REMOTE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if RELAUNCH_DETACHED {
        cmd.creation_flags(0x0000_0008); // DETACHED_PROCESS
    }

    let start_sys = std::time::SystemTime::now();
    let start = Instant::now();
    let mut proc = cmd.spawn().map_err(|e| format!("start {}: {e}", firefox.display()))?;
    // SR-O15: followed across a Troubleshoot Mode restart (launch_tree.rs).
    let mut follow = crate::launch_tree::Follow::new(follow_pre, proc.id(), install_dir, start, start_sys, visible);

    fn drain<R: std::io::Read + Send + 'static>(mut r: R) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
        rx
    }
    let out_rx = proc.stdout.take().map(drain);
    let err_rx = proc.stderr.take().map(drain);

    // Windows release builds report the headless downgrade (and other startup
    // errors) through a MessageBoxW, which blocks until dismissed: capture its
    // text and close it, then keep waiting for the exit.
    let mut dialog: Option<String> = None;
    let mut window: Option<String> = None;
    let mut windows: Vec<String> = Vec::new();
    let mut window_closed: Vec<usize> = Vec::new();
    // SR-F1 --relaunch-click: the button clicked instead of WM_CLOSE (once),
    // and when the harness may close the window itself (click failed, or
    // the window still there 10 s after it).
    let click_spec = if visible { crate::uia::relaunch_click() } else { None };
    let mut click: Option<crate::uia::Click> = None;
    let mut close_from: Option<Instant> = None;
    let exit = loop {
        // SR-O15: the launched process's tree and any restart process's.
        let pids = follow.poll();
        if !follow.root_has_exited() {
            match proc.try_wait() {
                Ok(Some(status)) => follow.root_exited(Some(status.code().unwrap_or(-1))),
                Ok(None) => {}
                Err(_) => break None,
            }
        }
        if follow.done() {
            break Some(follow.exit_code().unwrap_or(-1));
        }
        // Headless: the predicted restart's prompt is invisible and waits.
        if follow.headless_prompt_wait() {
            follow.end_headless_prompt();
            break None;
        }
        if start.elapsed() >= timeout {
            break None;
        }
        if let Some((hwnd, t)) = find_dialog_in(pids.clone()) {
            if dialog.is_none() {
                dialog = Some(t);
            }
            close_dialog(hwnd);
        }
        if visible {
            // The Troubleshoot Mode prompt is `follow`'s (recorded, closed).
            for (hwnd, class, title) in find_moz_windows_in(pids)
                .into_iter()
                .filter(|(_, _, t)| !t.contains(crate::session_launch::TROUBLESHOOT_TITLE))
            {
                if title.contains(DOWNGRADE_TITLE) {
                    if !window_closed.contains(&hwnd) {
                        window_closed.push(hwnd);
                        if window.is_none() {
                            let text = uia_text(hwnd, Duration::from_secs(15))
                                .unwrap_or_else(|e| format!("(text not read: {e})"));
                            window = Some(format!("{class}: {title} | text: {text}"));
                        }
                        if let (Some(spec), None) = (click_spec, click.as_ref()) {
                            let mut c = crate::uia::click_button(
                                hwnd,
                                &format!("the downgrade window ({class}: {title})"),
                                spec,
                                crate::uia::CLICK_TIMEOUT,
                                start,
                            );
                            if c.ok() {
                                c.after = Some(crate::uia::observe_after(hwnd, &title));
                                close_from = Some(Instant::now() + Duration::from_secs(10));
                            } else {
                                close_from = Some(Instant::now());
                            }
                            click = Some(c);
                        }
                    }
                    if click_spec.is_none() || close_from.is_some_and(|t| Instant::now() >= t) {
                        if let Some(c) = click.as_mut() {
                            c.fallback_close = true;
                        }
                        close_dialog(hwnd);
                    }
                } else {
                    let w = format!("{class}: {title}");
                    if !title.trim().is_empty() && !windows.contains(&w) {
                        windows.push(w);
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    };
    let elapsed_ms = start.elapsed().as_millis() as u64;
    if exit.is_none() {
        kill_tree(proc.id());
        follow.kill();
        let _ = proc.wait();
    }
    let crashreporter = kill_firefox_in(install_dir);
    cleanup_firefox_registrations(install_dir);

    // A leftover grandchild could keep a pipe open; don't hang on it.
    let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| -> String {
        rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(3)).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    };
    let mut stdout = collect(out_rx);
    let stderr = collect(err_rx);
    if !stderr.trim().is_empty() {
        if !stdout.is_empty() && !stdout.ends_with('\n') {
            stdout.push('\n');
        }
        stdout.push_str(&stderr);
    }

    let stamp_after = Stamp::read(profile_dir);
    let dialog_lockout = dialog.as_deref().is_some_and(|d| d.contains(LOCKOUT_MESSAGE)) || window.is_some();
    let verdict = match exit {
        _ if dialog_lockout && stamp_after == stamp_before && !crashreporter => RelaunchVerdict::Lockout,
        None => RelaunchVerdict::Started,
        Some(code) if code != 0 || crashreporter => RelaunchVerdict::Crashed,
        Some(_) => {
            let msg_ok = stdout.trim().is_empty() || stdout.contains(LOCKOUT_MESSAGE) || dialog_lockout;
            if stamp_before.is_some() && stamp_after == stamp_before && msg_ok {
                RelaunchVerdict::Lockout
            } else {
                RelaunchVerdict::Exited
            }
        }
    };
    let verdict = if crashreporter && verdict == RelaunchVerdict::Started { RelaunchVerdict::Crashed } else { verdict };
    // SR-O10: a startup message box, then an exit before any browser window.
    let verdict = match verdict {
        RelaunchVerdict::Crashed | RelaunchVerdict::Exited
            if exit.is_some() && !crashreporter && windows.is_empty() && no_start_box(dialog.iter()).is_some() =>
        {
            RelaunchVerdict::NoStart
        }
        v => v,
    };
    // SR-O15: a Troubleshoot Mode restart ended at its prompt (closed = quit,
    // exit 0 with the stamp unchanged, which the rule above calls LOCKOUT;
    // headless: killed, which it calls STARTED). A crash stays CRASHED.
    let follow = follow.finish(dialog_lockout || verdict == RelaunchVerdict::NoStart);
    let verdict = match verdict {
        RelaunchVerdict::Started | RelaunchVerdict::Exited | RelaunchVerdict::Lockout
            if !dialog_lockout && !crashreporter && follow.troubleshoot().is_some() =>
        {
            RelaunchVerdict::Troubleshoot
        }
        v => v,
    };

    Ok(Relaunch {
        verdict,
        exit,
        elapsed_ms,
        stdout,
        dialog,
        stamp_before,
        stamp_after,
        crashreporter,
        visible,
        window,
        windows,
        click,
        follow: Some(follow),
    })
}

/// Create `profile_dir` (if needed) with the harness `user.js`.
pub fn new_harness_profile(profile_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(profile_dir).map_err(|e| format!("create {}: {e}", profile_dir.display()))?;
    write_harness_user_js(profile_dir)
}

/// Launch `install_dir\firefox.exe` headless on `profile_dir` until its
/// `compatibility.ini` carries `want` (or `timeout`), let it run `linger`
/// more, then kill it. Returns the ms until the stamp appeared, or `None`
/// if it never did.
pub fn stamp_profile(
    install_dir: &Path,
    profile_dir: &Path,
    want: &Stamp,
    timeout: Duration,
    linger: Duration,
) -> Result<Option<u64>, String> {
    let firefox = install_dir.join("firefox.exe");
    crate::crash_report::check_install(install_dir, "the stamping tree")?; // SR-O24
    let _update_lock = crate::update_lock::hold(install_dir); // SR-O6
    let start = Instant::now();
    let mut proc = firefox_command(&firefox, install_dir, profile_dir)
        .spawn()
        .map_err(|e| format!("start {}: {e}", firefox.display()))?;
    let mut stamped = None;
    while start.elapsed() < timeout {
        if Stamp::read(profile_dir).as_ref() == Some(want) {
            stamped = Some(start.elapsed().as_millis() as u64);
            break;
        }
        if let Ok(Some(_)) = proc.try_wait() {
            // Exited early; one last look at the stamp below.
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if stamped.is_none() && Stamp::read(profile_dir).as_ref() == Some(want) {
        stamped = Some(start.elapsed().as_millis() as u64);
    }
    if stamped.is_some() {
        thread::sleep(linger);
    }
    kill_tree(proc.id());
    let _ = proc.wait();
    kill_firefox_in(install_dir);
    cleanup_firefox_registrations(install_dir);
    Ok(stamped)
}

/// `remove_dir_all`, retrying for up to 5 s after killing Firefox processes
/// under `dir` (a just-killed process can hold files for a moment).
pub fn remove_tree_retry(dir: &Path) -> Result<(), String> {
    let start = Instant::now();
    loop {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if start.elapsed() >= Duration::from_secs(5) => {
                return Err(format!("remove {}: {e}", dir.display()))
            }
            Err(_) => {
                kill_firefox_in(dir);
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// `fs::rename`, retrying for up to 10 s (a leftover process holding a file
/// makes the rename fail with "Access is denied"). O6: first terminates every
/// process whose image is under `src` (a kept stray, its content processes,
/// `crashhelper.exe`, ...) and waits up to 10 s for them to exit, so their
/// handles are closed before the first attempt; again on each retry.
pub fn rename_retry(src: &Path, dst: &Path) -> Result<(), String> {
    let reaped = reap_processes_in(src, Duration::from_secs(10));
    if !reaped.is_empty() {
        println!("    rename: waited for {} process(es) under {}: {}", reaped.len(), src.display(), reaped.join(", "));
    }
    let start = Instant::now();
    loop {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if start.elapsed() >= Duration::from_secs(10) => {
                let left = reap_processes_in(src, Duration::from_secs(1));
                let note = if left.is_empty() { String::new() } else { format!(" (processes under it: {})", left.join(", ")) };
                return Err(format!("rename {} -> {}: {e}{note}", src.display(), dst.display()));
            }
            Err(_) => {
                reap_processes_in(src, Duration::from_secs(2));
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// First snapshot path that doesn't exist yet: `want` itself, else
/// `want-2`, `want-3`, ... Existing snapshots are never overwritten.
pub fn free_snapshot_path(want: &Path) -> PathBuf {
    if !want.exists() {
        return want.to_path_buf();
    }
    let name = want.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    (2u32..)
        .map(|i| want.with_file_name(format!("{name}-{i}")))
        .find(|p| !p.exists())
        .expect("unbounded suffix search")
}

// --- --install-root / --fill-to (I1, S5) -------------------------------------

static INSTALL_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// `--install-root <dir>` (I1): set once, before the sweep. `dir` must be
/// absolute and canonical (the updater's `IsValidFullPath` refuses anything
/// else, and `PathContainsInvalidLinks` refuses a junction, which is why the
/// install is not simply linked from `work/`).
pub fn set_install_root(dir: PathBuf) {
    let _ = INSTALL_ROOT.set(dir);
}

pub fn install_root() -> Option<&'static Path> {
    INSTALL_ROOT.get().map(PathBuf::as_path)
}

/// The directory holding a run's `install\` (and, `--staged`, the updater's
/// `install.bak\`): `run_dir`, or `<install-root>\<run name>`.
pub fn install_parent(run_dir: &Path) -> PathBuf {
    match (install_root(), run_dir.file_name()) {
        (Some(root), Some(name)) => root.join(name),
        _ => run_dir.to_path_buf(),
    }
}

/// A sweep attempt's install tree (`<run>\install`, or under `--install-root`).
pub fn install_path(run_dir: &Path) -> PathBuf {
    install_parent(run_dir).join("install")
}

/// The `--fill-to` filler, beside `install\` (never classified, never copied back).
pub const FILLER_NAME: &str = "fill-to.filler";

/// `--install-root` (I1): delete the `--fill-to` filler, then move (same
/// volume) or copy and delete (another volume) everything in
/// `<install-root>\<run>\` into `run_dir`, and remove `<install-root>\<run>\`.
/// Called before the snapshot rename. Returns the report line.
pub fn bring_install_home(run_dir: &Path) -> Result<Option<String>, String> {
    if install_root().is_none() {
        return Ok(None);
    }
    let parent = install_parent(run_dir);
    if !parent.exists() {
        return Ok(None);
    }
    let how = bring_dir_home(&parent, run_dir, FILLER_NAME, "--install-root")?;
    Ok(Some(format!("  install-root: {how} back from {} (now removed)\n", parent.display())))
}

/// `--install-root` (I1) / `--profile-root` (SR-E2): delete `parent`'s filler
/// (`filler`, if there), then move (same volume) or copy and delete (another
/// volume) everything in `parent` into `run_dir` (never overwriting: `flag`
/// names the option in that error), and remove `parent`. Returns what was
/// moved / copied.
pub fn bring_dir_home(parent: &Path, run_dir: &Path, filler: &str, flag: &str) -> Result<String, String> {
    let filler = parent.join(filler);
    if filler.exists() {
        fs::remove_file(&filler).map_err(|e| format!("delete {}: {e}", filler.display()))?;
    }
    let mut moved = Vec::new();
    let mut copied = Vec::new();
    for entry in fs::read_dir(parent).map_err(|e| format!("read {}: {e}", parent.display()))? {
        let entry = entry.map_err(|e| format!("read entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let src = entry.path();
        let dst = run_dir.join(&name);
        if dst.exists() {
            return Err(format!("{flag}: {} already exists, not overwriting it", dst.display()));
        }
        if fs::rename(&src, &dst).is_ok() {
            moved.push(name);
        } else {
            if src.is_dir() {
                copy_tree(&src, &dst)?;
            } else {
                fs::copy(&src, &dst).map_err(|e| format!("copy {}: {e}", src.display()))?;
            }
            copied.push(name);
        }
    }
    remove_tree_retry(parent)?;
    let mut how = Vec::new();
    if !moved.is_empty() {
        how.push(format!("moved {}", moved.join(", ")));
    }
    if !copied.is_empty() {
        how.push(format!("copied {}", copied.join(", ")));
    }
    Ok(if how.is_empty() { "nothing".to_string() } else { how.join("; ") })
}

/// (free bytes available to the caller, cluster size, volume root) of the
/// volume holding `path` (which must exist).
pub fn volume_space(path: &Path) -> Result<(u64, u64, String), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetVolumePathNameW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 512];
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(format!("GetVolumePathNameW({}) failed: {}", path.display(), std::io::Error::last_os_error()));
    }
    let len = root.iter().position(|&c| c == 0).unwrap_or(root.len());
    let root_str = String::from_utf16_lossy(&root[..len]);
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return Err(format!("GetDiskFreeSpaceExW({}) failed: {}", path.display(), std::io::Error::last_os_error()));
    }
    let (mut spc, mut bps, mut nfc, mut tnc) = (0u32, 0u32, 0u32, 0u32);
    if unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut nfc, &mut tnc) } == 0 {
        return Err(format!("GetDiskFreeSpaceW({root_str}) failed: {}", std::io::Error::last_os_error()));
    }
    Ok((avail, (spc as u64 * bps as u64).max(1), root_str))
}

pub fn round_up(n: u64, cluster: u64) -> u64 {
    n.div_ceil(cluster) * cluster
}

pub fn mb(n: u64) -> String {
    format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
}

/// `--fill-to FILE` (I1): what the updater writes on the install volume
/// before FILE's new content (built by `fill_spec` in main.rs from the MAR).
pub struct FillSpec {
    pub file: String,
    /// In write order: the callback copy (`firefox.exe.moz-callback`, at
    /// start), every `updating\N.patch` (PREPARE, partials), then the new
    /// content of each `patch`/`add` action before FILE's (DRAFT for 156+,
    /// EXECUTE for older updaters: same order and sizes).
    pub writes_before: Vec<(String, u64)>,
    /// FILE's new (TO) size.
    pub file_size: u64,
    /// `--fill-slack` (I2b-run): signed bytes added to the free space left.
    pub slack: i64,
}

impl FillSpec {
    /// (bytes written before FILE, FILE's bytes), each write rounded up to `cluster`.
    pub fn budget(&self, cluster: u64) -> (u64, u64) {
        let before = self.writes_before.iter().map(|(_, n)| round_up(*n, cluster)).sum();
        (before, round_up(self.file_size, cluster))
    }

    /// The filler size that leaves space for the writes before FILE plus half
    /// of FILE, or an error with the budget if `free` is already smaller than
    /// the writes before FILE (the point is out of reach).
    pub fn filler_for(&self, free: u64, cluster: u64, free_note: &str) -> Result<u64, String> {
        let (before, file_bytes) = self.budget(cluster);
        let target = before + file_bytes / 2;
        let target = if self.slack < 0 {
            target.saturating_sub(self.slack.unsigned_abs())
        } else {
            target + self.slack as u64
        };
        if free < before.min(target) {
            return Err(format!(
                "--fill-to {}: out of reach: {free_note} {} ({free} bytes), but the updater writes {} ({before} \
                 bytes) before {} ({}), so space runs out earlier without any filler (filler size would be -{}). \
                 Use a larger volume or an earlier FILE.",
                self.file,
                mb(free),
                mb(before),
                self.file,
                self.breakdown(cluster),
                mb(target - free),
            ));
        }
        Ok(free.saturating_sub(target) / cluster * cluster)
    }

    pub fn breakdown(&self, cluster: u64) -> String {
        let sum = |pred: &dyn Fn(&str) -> bool| -> (usize, u64) {
            let v: Vec<u64> =
                self.writes_before.iter().filter(|(w, _)| pred(w)).map(|(_, n)| round_up(*n, cluster)).collect();
            (v.len(), v.iter().sum())
        };
        let (n_patches, patches) = sum(&|w| w.starts_with("updating\\"));
        let (_, callback) = sum(&|w| w.ends_with(".moz-callback"));
        let (n_actions, actions) = sum(&|w| !w.starts_with("updating\\") && !w.ends_with(".moz-callback"));
        format!(
            "{} for {n_patches} patch file(s) in PREPARE, {} callback copy, {} of new content for the \
             {n_actions} patch/add action(s) before it; {} itself is {}",
            mb(patches),
            mb(callback),
            mb(actions),
            self.file,
            mb(round_up(self.file_size, cluster))
        ) + &if self.slack != 0 { format!("; --fill-slack {} bytes", self.slack) } else { String::new() }
    }
}

/// `--fill-to` (I1): the budget as computed after staging, and the filler.
pub struct FillInfo {
    pub file: String,
    pub volume: String,
    pub cluster: u64,
    pub free_before: u64,
    pub bytes_before: u64,
    pub file_bytes: u64,
    pub filler: u64,
    pub free_after: u64,
    pub breakdown: String,
}

impl FillInfo {
    pub fn render(&self) -> String {
        format!(
            "fill-to {}: volume {} (cluster {} bytes), free after staging {} ({} bytes)\n  \
             the updater writes {} before {} ({})\n  \
             filler {} ({} bytes, {FILLER_NAME} beside install\\), free space left {} ({} bytes): \
             {} into {}'s {}\n",
            self.file,
            self.volume,
            self.cluster,
            mb(self.free_before),
            self.free_before,
            mb(self.bytes_before),
            self.file,
            self.breakdown,
            mb(self.filler),
            self.filler,
            mb(self.free_after),
            self.free_after,
            mb(self.free_after.saturating_sub(self.bytes_before)),
            self.file,
            mb(self.file_bytes),
        )
    }
}

/// Create the `--fill-to` filler in `dir` (the install's parent) after
/// staging: `SetEndOfFile` allocates the clusters of a non-sparse NTFS file,
/// as `fsutil file createnew` does.
fn plant_filler(dir: &Path, spec: &FillSpec) -> Result<FillInfo, String> {
    let (free_before, cluster, volume) = volume_space(dir)?;
    let filler = spec.filler_for(free_before, cluster, "free space after staging is")?;
    let path = dir.join(FILLER_NAME);
    let f = fs::File::create(&path).map_err(|e| format!("--fill-to: create {}: {e}", path.display()))?;
    f.set_len(filler).map_err(|e| format!("--fill-to: extend {} to {filler} bytes: {e}", path.display()))?;
    drop(f);
    let (free_after, _, _) = volume_space(dir)?;
    let (bytes_before, file_bytes) = spec.budget(cluster);
    Ok(FillInfo {
        file: spec.file.clone(),
        volume,
        cluster,
        free_before,
        bytes_before,
        file_bytes,
        filler,
        free_after,
        breakdown: spec.breakdown(cluster),
    })
}

fn indent4(text: &str) -> String {
    text.lines().map(|l| format!("    {l}\n")).collect()
}

/// Copy a profile, skipping `parent.lock`, so a control run (e.g.
/// `--allow-downgrade`) can't disturb the preserved profile's stamp.
pub fn copy_profile(src: &Path, dst: &Path) -> Result<(), String> {
    copy_tree_filtered(src, dst, &|name| !name.eq_ignore_ascii_case("parent.lock"))
}

// --- helpers --------------------------------------------------------------

/// Which profile the updater's callback `firefox.exe` is pointed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackProfile {
    /// `<run>/cbprofile`, isolated from the mid-update launch's profile.
    Separate,
    /// The attempt's `<run>/ffprofile` (the updater relaunches the user's profile).
    Same,
}

/// Append the callback args (`<install> <firefox.exe>`) plus the arguments
/// the updater forwards to the callback, so that it never touches the
/// developer's real profiles. Creates the callback profile with `user.js`.
fn push_callback_args(
    args: &mut Vec<String>,
    install_dir: &Path,
    firefox: &Path,
    run_dir: &Path,
    mode: CallbackProfile,
) -> Result<(), String> {
    let cb_profile = match mode {
        CallbackProfile::Separate => run_dir.join("cbprofile"),
        CallbackProfile::Same => run_dir.join("ffprofile"),
    };
    fs::create_dir_all(&cb_profile).map_err(|e| format!("create callback profile: {e}"))?;
    write_harness_user_js(&cb_profile)?;
    args.push(install_dir.to_string_lossy().into_owned());
    args.push(firefox.to_string_lossy().into_owned());
    // --callback-remote (O13): a callback that can remote its command line
    // (ending with the marker URL) into a live stray on the same profile.
    if callback_remote() && mode == CallbackProfile::Same {
        args.push("--profile".to_string());
        args.push(cb_profile.to_string_lossy().into_owned());
        args.push(marker_url(&run_name(run_dir))?);
        return Ok(());
    }
    // --callback-visible (SR-O12): a visible callback on the seeded profile,
    // with the session-test prefs (the write above replaced user.js).
    if callback_visible() && mode == CallbackProfile::Same {
        crate::session_launch::ensure_session_user_js(&cb_profile)?;
        args.push("--new-instance".to_string());
        args.push("--profile".to_string());
        args.push(cb_profile.to_string_lossy().into_owned());
        return Ok(());
    }
    args.push("--headless".to_string());
    args.push("--new-instance".to_string());
    args.push("--profile".to_string());
    args.push(cb_profile.to_string_lossy().into_owned());
    Ok(())
}

const HARNESS_USER_JS: &str = r#"// Written by the bug1681745-repro harness to prevent side effects.
user_pref("app.update.background.enabled", false);
user_pref("app.update.auto", false);
user_pref("toolkit.winRegisterApplicationRestart", false);
user_pref("browser.startup.windowsLaunchOnLogin.enabled", false);
user_pref("default-browser-agent.enabled", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
"#;

fn write_harness_user_js(profile_dir: &Path) -> Result<(), String> {
    fs::write(profile_dir.join("user.js"), HARNESS_USER_JS)
        .map_err(|e| format!("write user.js: {e}"))?;
    ensure_glean_pref(profile_dir)
}

/// SR-O21: FOG's test pref. At -1 its uploader fakes a 200 for every ping
/// before any request (`viaduct_uploader.rs`, after the `FOG_TooLateToSend`
/// check) and keeps recording on (`init/mod.rs`), so no Glean ping reaches
/// Mozilla's servers and SR-O20's 30 s shutdown stall (a doomed upload left
/// uncompleted by viaduct-necko) cannot happen. `datareporting.policy.
/// dataSubmissionEnabled` (`HARNESS_USER_JS`) only gates legacy telemetry.
pub const GLEAN_PORT_PREF: &str = "telemetry.fog.test.localhost_port";

/// SR-O21 `--glean-upload`: keep FOG's real uploads (the pref written at its
/// default 0, overriding a -1 that `prefs.js` kept from an earlier launch).
static GLEAN_UPLOAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_glean_upload() {
    GLEAN_UPLOAD.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn glean_upload() -> bool {
    GLEAN_UPLOAD.load(std::sync::atomic::Ordering::SeqCst)
}

/// The `user.js` line for `GLEAN_PORT_PREF`.
pub fn glean_pref_line() -> String {
    format!("user_pref(\"{GLEAN_PORT_PREF}\", {});", if glean_upload() { 0 } else { -1 })
}

/// SR-O21: make `profile/user.js` carry `glean_pref_line()` (any other line
/// for the pref dropped, the file rewritten only if that changes it). Called
/// for every harness profile (`write_harness_user_js`), every session
/// launch's profile (`session_launch::ensure_session_user_js`, so carried
/// and copied profiles of older runs too) and every relaunch.
pub fn ensure_glean_pref(profile: &Path) -> Result<(), String> {
    let path = profile.join("user.js");
    let old = fs::read_to_string(&path).unwrap_or_default();
    let want = glean_pref_line();
    let needle = format!("\"{GLEAN_PORT_PREF}\"");
    let mut js = String::with_capacity(old.len() + want.len() + 2);
    for line in old.split_inclusive('\n') {
        if !line.contains(&needle) {
            js.push_str(line);
        }
    }
    if !js.is_empty() && !js.ends_with('\n') {
        js.push_str("\r\n");
    }
    js.push_str(&want);
    js.push_str("\r\n");
    if js == old {
        return Ok(());
    }
    fs::write(&path, js).map_err(|e| format!("write {}: {e}", path.display()))
}

fn firefox_command(firefox: &Path, install_dir: &Path, profile_dir: &Path) -> Command {
    let mut cmd = Command::new(firefox);
    cmd.current_dir(install_dir)
        .args([
            "--headless",
            "--new-instance",
            "--profile",
            &profile_dir.to_string_lossy(),
        ])
        .env("MOZ_NO_REMOTE", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub(crate) fn wait_with_timeout(proc: &mut std::process::Child, timeout: Duration) -> Option<i32> {
    let start = Instant::now();
    loop {
        match proc.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    return None;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// `roots` followed by all their descendants in `entries` (`process_entries`).
pub(crate) fn tree_of(entries: &[(u32, u32, String)], roots: &[u32]) -> Vec<u32> {
    let mut tree: Vec<u32> = Vec::new();
    for &r in roots {
        if !tree.contains(&r) {
            tree.push(r);
        }
    }
    let mut i = 0;
    while i < tree.len() {
        let parent = tree[i];
        for (child, ppid, _) in entries {
            if *ppid == parent && !tree.contains(child) {
                tree.push(*child);
            }
        }
        i += 1;
    }
    tree
}

/// `pid` followed by all its descendants (one Toolhelp snapshot).
pub(crate) fn process_tree(pid: u32) -> Vec<u32> {
    let entries = process_entries();
    if entries.is_empty() {
        return vec![pid];
    }
    tree_of(&entries, &[pid])
}

/// Suspend (`suspend = true`) or resume every thread owned by `pid` (only
/// that process, not its descendants). Returns how many threads were hit.
fn set_threads_suspended(pid: u32, suspend: bool) -> Result<usize, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME};

    let verb = if suspend { "suspend" } else { "resume" };
    let mut count = 0usize;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(format!("{verb} pid {pid}: thread snapshot failed: {}", std::io::Error::last_os_error()));
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        if Thread32First(snap, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let h = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !h.is_null() {
                        let r = if suspend { SuspendThread(h) } else { ResumeThread(h) };
                        if r != u32::MAX {
                            count += 1;
                        }
                        CloseHandle(h);
                    }
                }
                if Thread32Next(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    if count == 0 {
        return Err(format!("{verb} pid {pid}: no thread could be {verb}ed"));
    }
    Ok(count)
}

/// Suspend all threads of `pid` (the updater). Returns the thread count.
pub fn suspend_process(pid: u32) -> Result<usize, String> {
    set_threads_suspended(pid, true)
}

/// Resume all threads of `pid` suspended by `suspend_process`.
pub fn resume_process(pid: u32) -> Result<usize, String> {
    set_threads_suspended(pid, false)
}

/// Terminate `pid` and its descendants and wait (bounded, 5 s in all) until
/// each one has exited: `TerminateProcess` is asynchronous, and a process's
/// open file handles close only once it is gone (O6).
pub(crate) fn kill_tree(pid: u32) {
    let handles: Vec<_> = process_tree(pid).into_iter().filter_map(terminate_pid).collect();
    wait_exited(handles, Duration::from_secs(5));
}

/// `TerminateProcess` on `pid`; the handle (`SYNCHRONIZE`) to wait on, if opened.
fn terminate_pid(pid: u32) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return None;
    }
    unsafe {
        let _ = TerminateProcess(handle, 1);
    }
    Some(handle)
}

/// Wait for every process handle to be signaled, sharing one deadline, then
/// close them. Returns how many were still running at the deadline.
fn wait_exited(handles: Vec<windows_sys::Win32::Foundation::HANDLE>, limit: Duration) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let deadline = Instant::now() + limit;
    let mut alive = 0;
    for h in handles {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if unsafe { WaitForSingleObject(h, left) } != WAIT_OBJECT_0 {
            alive += 1;
        }
        unsafe {
            CloseHandle(h);
        }
    }
    alive
}

/// O6: terminate every process (any image name) whose image is under `dir`
/// and wait for them to exit, bounded by `limit`. Returns the image names
/// found, with ` (still running)` for those that outlived the limit.
pub fn reap_processes_in(dir: &Path, limit: Duration) -> Vec<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    // Trailing separator: `work\x-iter1` must not match `work\x-iter10`.
    let mut prefix = dir.to_string_lossy().to_lowercase();
    if !prefix.ends_with('\\') {
        prefix.push('\\');
    }
    let own = std::process::id();
    let mut found = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0 && pid != own {
                    let h = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                        0,
                        pid,
                    );
                    if !h.is_null() {
                        let mut buf = [0u16; 1024];
                        let mut len = buf.len() as u32;
                        let under = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0
                            && OsString::from_wide(&buf[..len as usize])
                                .to_string_lossy()
                                .to_lowercase()
                                .starts_with(&prefix);
                        if under {
                            let _ = TerminateProcess(h, 1);
                            let nul = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                            found.push((OsString::from_wide(&entry.szExeFile[..nul]).to_string_lossy().into_owned(), pid, h));
                        } else {
                            CloseHandle(h);
                        }
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    let deadline = Instant::now() + limit;
    found
        .into_iter()
        .map(|(name, pid, h)| {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            let exited = unsafe { WaitForSingleObject(h, left) } == WAIT_OBJECT_0;
            unsafe {
                CloseHandle(h);
            }
            format!("{name} (pid {pid}){}", if exited { "" } else { " (still running)" })
        })
        .collect()
}

/// A visible Win32 dialog (`#32770`, e.g. a `MessageBoxW`) owned by `pid` or
/// one of its descendants: `(hwnd, "title: text of its child controls")`.
pub(crate) fn find_dialog(pid: u32) -> Option<(usize, String)> {
    find_dialog_in(process_tree(pid))
}

/// `find_dialog` for a set of processes (SR-O7: a launch followed across a
/// Firefox restart, `launch_tree::LaunchTree::pids`).
pub(crate) fn find_dialog_in(pids: Vec<u32>) -> Option<(usize, String)> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible,
    };

    struct Search {
        pids: Vec<u32>,
        found: Option<(usize, String)>,
    }
    fn text(h: HWND, class: bool) -> String {
        let mut buf = [0u16; 1024];
        let n = unsafe {
            if class {
                GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32)
            } else {
                GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32)
            }
        };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
    unsafe extern "system" fn child(h: HWND, l: LPARAM) -> BOOL {
        let out = &mut *(l as *mut Vec<String>);
        let t = text(h, false);
        if !t.trim().is_empty() && text(h, true) == "Static" {
            out.push(t.trim().to_string());
        }
        1
    }
    unsafe extern "system" fn top(h: HWND, l: LPARAM) -> BOOL {
        let s = &mut *(l as *mut Search);
        let mut owner = 0u32;
        GetWindowThreadProcessId(h, &mut owner);
        if s.pids.contains(&owner) && IsWindowVisible(h) != 0 && text(h, true) == "#32770" {
            let mut parts: Vec<String> = Vec::new();
            EnumChildWindows(h, Some(child), &mut parts as *mut Vec<String> as LPARAM);
            s.found = Some((h as usize, format!("{}: {}", text(h, false), parts.join(" "))));
            return 0;
        }
        1
    }

    let mut s = Search { pids, found: None };
    unsafe {
        EnumWindows(Some(top), &mut s as *mut Search as LPARAM);
    }
    s.found
}

pub(crate) fn close_dialog(hwnd: usize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    unsafe {
        PostMessageW(hwnd as windows_sys::Win32::Foundation::HWND, WM_CLOSE, 0, 0);
    }
}

/// `--relaunch-visible` (G16, O5): visible top-level Gecko windows
/// (`MozillaDialogClass` / `MozillaWindowClass`) owned by one of `pids`
/// (SR-O7: a launch's processes, as `find_dialog_in`): `(hwnd, class, title)`.
pub(crate) fn find_moz_windows_in(pids: Vec<u32>) -> Vec<(usize, String, String)> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search {
        pids: Vec<u32>,
        found: Vec<(usize, String, String)>,
    }
    unsafe extern "system" fn top(h: HWND, l: LPARAM) -> BOOL {
        let s = &mut *(l as *mut Search);
        let mut owner = 0u32;
        GetWindowThreadProcessId(h, &mut owner);
        if s.pids.contains(&owner) && IsWindowVisible(h) != 0 {
            let mut buf = [0u16; 512];
            let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
            let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            if class == "MozillaDialogClass" || class == "MozillaWindowClass" {
                let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
                let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                s.found.push((h as usize, class, title));
            }
        }
        1
    }
    let mut s = Search { pids, found: Vec::new() };
    unsafe {
        EnumWindows(Some(top), &mut s as *mut Search as LPARAM);
    }
    s.found
}

/// The accessible names under `hwnd`, via UI Automation in a Windows
/// PowerShell child (best effort, `timeout`): the text of a Gecko window,
/// which has no Win32 child controls. Joined with " | ".
pub(crate) fn uia_text(hwnd: usize, timeout: Duration) -> Result<String, String> {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName UIAutomationClient; Add-Type -AssemblyName UIAutomationTypes; \
         $e = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]{hwnd}); \
         $names = @(); \
         foreach ($i in 1..5) {{ \
           $all = $e.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition); \
           $names = @($all | ForEach-Object {{ $_.Current.Name }} | Where-Object {{ $_ -and $_.Trim() }}); \
           if ($names.Count -ge 3) {{ break }}; Start-Sleep -Milliseconds 500 \
         }}; \
         $names | Select-Object -Unique | ForEach-Object {{ $_.Trim() }}"
    );
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::crash_report::host_env(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start powershell: {e}"))?;
    let mut out = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_end(o, &mut buf);
        }
        buf
    });
    if wait_with_timeout(&mut child, timeout).is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("UI Automation timed out after {} s", timeout.as_secs()));
    }
    let bytes = reader.join().unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let parts: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if parts.is_empty() {
        return Err("UI Automation returned no names".to_string());
    }
    Ok(parts.join(" | "))
}

/// One `firefox.exe` launched by the updater's callback: a direct child of
/// the updater, or a `firefox.exe` started by one (a non-headless launcher
/// process hands over to its browser process and exits at once).
pub struct CallbackProc {
    pub pid: u32,
    /// The tracked callback process that started it; `None` = the updater.
    pub parent: Option<u32>,
    /// Milliseconds from the updater's start to the first sight.
    pub seen_ms: u64,
    /// Exit code and the ms (from the updater's start) it was seen; `None` =
    /// still running at the teardown (killed by it).
    pub exit: Option<(i32, u64)>,
}

/// `--callback-remote` (O13): what the watch needs to know about the run.
pub struct RemoteCtx {
    /// `work/<run>` name, the last segment of the marker URL.
    pub run: String,
    pub install_dir: PathBuf,
    /// `<run>/stray-console.txt` (`stray_command`).
    pub console: PathBuf,
}

/// `--callback-remote` (O13): one request for the run's marker URL at the
/// harness's loopback listener.
pub struct RemoteHit {
    pub ms: u64,
    pub request: String,
    /// The connecting process and its ancestors ("pid N name < ...").
    pub owner: String,
    pub from_stray: bool,
    pub from_callback: bool,
}

/// `--callback-remote` (O13): the remoting evidence.
#[derive(Default)]
pub struct RemoteInfo {
    /// The marker URL passed as the callback's last argument.
    pub url: String,
    pub stray_pid: Option<u32>,
    /// `Mozilla_*_RemoteWindow` message windows (nsWinRemoteServer) owned by
    /// a process under the install dir, at the first sight of the callback.
    pub servers: Option<Vec<String>>,
    /// The same, when every callback process had exited.
    pub servers_after: Option<Vec<String>>,
    /// Lines of the stray's console at the first sight of the callback.
    pub console_before: Option<Vec<String>>,
    /// Its lines when every callback process had exited.
    pub console_after: Option<Vec<String>>,
    /// How long the teardown waited for the marker URL after the callback.
    pub linger: String,
    pub hits: Vec<RemoteHit>,
}

/// `--callback-profile same` (G16, O3): what the updater's own callback
/// `firefox.exe` (on the stray's `ffprofile/`) did: the processes, the
/// startup message boxes it showed (text, then closed by the harness), and
/// how the wait ended.
#[derive(Default)]
pub struct CallbackInfo {
    pub procs: Vec<CallbackProc>,
    /// `(+ms, "title: text")` of each message box seen (then closed).
    pub dialogs: Vec<(u64, String)>,
    /// Updater exit seen at (ms from its start).
    pub updater_exit_ms: Option<u64>,
    pub settle: String,
    /// SR-O3: the callback processes still running when `settle` timed out,
    /// i.e. ended by the harness's teardown (`kill_firefox_in`: exit 1).
    pub killed: Vec<u32>,
    /// `--callback-remote` (O13).
    pub remote: Option<RemoteInfo>,
    /// SR-O12 `--callback-visible`: `session_launch::adopt_pre`, taken at the
    /// first sight of the callback (consumed by the drive).
    pub adopt_pre: Option<crate::session_launch::AdoptPre>,
    /// SR-O12: the visible callback driven as a session launch (`Clean`).
    pub session: Option<crate::session_launch::SessionLaunch>,
    /// SR-O12: which processes were driven (launcher -> browser), or why not.
    pub visible_note: String,
}

impl CallbackInfo {
    /// The verdict for reports: `verdict()`, or for a visible callback
    /// (SR-O12) its session-launch verdict (`StepVerdict::of`).
    pub fn verdict_text(&self) -> String {
        match &self.session {
            Some(l) => {
                let (g, o) = l.hit_count();
                // SR-O17: a --callback-exit other than clean is named.
                let mode = match l.exit_mode {
                    crate::session_launch::SessionExit::Clean => String::new(),
                    m => format!(" (--callback-exit {})", m.label()),
                };
                format!(
                    "VISIBLE {} (hits {g}/{o}, {}{mode}, startup cache {})",
                    crate::session_seq::StepVerdict::of(l).text(),
                    l.end_label(),
                    l.cache.short()
                )
            }
            None => self.verdict().to_string(),
        }
    }

    pub fn verdict(&self) -> &'static str {
        let d = |pat: &str| self.dialogs.iter().any(|(_, t)| t.contains(pat));
        if self.procs.is_empty() {
            "NOT LAUNCHED"
        } else if d(LOCKOUT_MESSAGE) {
            "DOWNGRADE BLOCK"
        } else if d("already running") {
            "PROFILE LOCKED"
        } else if !self.dialogs.is_empty() && self.procs.iter().all(|p| p.exit.is_some()) {
            // SR-O10: a startup message box, then the exit (`no_start_box`).
            "NO-START (message box)"
        } else if !self.dialogs.is_empty() {
            "OTHER DIALOG"
        } else if self.remote.as_ref().is_some_and(|r| r.hits.iter().any(|h| h.from_stray)) {
            "REMOTED (the stray opened the callback's URL)"
        } else if !self.killed.is_empty() || self.procs.iter().any(|p| p.exit.is_none()) {
            // SR-O3: a callback that started (e.g. a same-major rollback, no
            // downgrade check) and was still running after the settle: the
            // teardown killed it, so its exit code is the harness's.
            "STARTED (still running after the settle, killed by the teardown)"
        } else {
            "EXITED"
        }
    }

    pub fn render(&self) -> String {
        let mut s = format!("callback (--callback-profile same, on ffprofile/): {}\n", self.verdict_text());
        for p in &self.procs {
            s.push_str(&format!(
                "  pid {}{} seen at +{}ms (updater exit at {}): {}\n",
                p.pid,
                p.parent.map_or(String::new(), |pp| format!(" (started by callback pid {pp})")),
                p.seen_ms,
                self.updater_exit_ms.map_or("?".to_string(), |ms| format!("+{ms}ms")),
                match p.exit {
                    Some((code, ms)) if self.killed.contains(&p.pid) => {
                        format!("still running after the settle, killed by the teardown (exit {code} at +{ms}ms)")
                    }
                    Some((code, ms)) => format!("exited {code} at +{ms}ms"),
                    None => "still running at the teardown (killed)".to_string(),
                }
            ));
        }
        for (ms, t) in &self.dialogs {
            s.push_str(&format!("  dialog at +{ms}ms (closed by the harness): {t}\n"));
        }
        s.push_str(&format!("  wait: {}\n", self.settle));
        if !self.visible_note.is_empty() {
            s.push_str(&format!("  visible callback (--callback-visible, SR-O12): {}\n", self.visible_note));
        }
        if let Some(l) = &self.session {
            for line in l.render().lines() {
                s.push_str(&format!("  {line}\n"));
            }
        }
        if let Some(r) = &self.remote {
            s.push_str(&format!(
                "  remoting (--callback-remote): callback = firefox.exe --profile ffprofile {} (no --headless, no --new-instance, no MOZ_NO_REMOTE); stray = --headless --profile ffprofile, pid {}\n",
                r.url,
                r.stray_pid.map_or("?".to_string(), |p| p.to_string())
            ));
            for (when, list) in [("the callback's start", &r.servers), ("the callback's exit", &r.servers_after)] {
                match list {
                    None => s.push_str(&format!("  stray remote server at {when}: not probed\n")),
                    Some(v) if v.is_empty() => s.push_str(&format!("  stray remote server at {when}: NONE found\n")),
                    Some(v) => {
                        for w in v {
                            s.push_str(&format!("  stray remote server at {when}: {w}\n"));
                        }
                    }
                }
            }
            if let (Some(a), Some(z)) = (&r.console_before, &r.console_after) {
                s.push_str(&format!(
                    "  stray console (stray-console.txt): {} lines at the callback's start, {} 1 s after its exit{}\n",
                    a.len(),
                    z.len(),
                    if z.len() > a.len() { ", new lines:" } else { "" }
                ));
                for l in z.iter().skip(a.len()).take(40) {
                    s.push_str(&format!("    | {l}\n"));
                }
            }
            if !r.linger.is_empty() {
                s.push_str(&format!("  marker wait: {}\n", r.linger));
            }
            if r.hits.is_empty() {
                s.push_str("  marker URL: never requested (no browser ran the callback's command line)\n");
            }
            for h in &r.hits {
                let who = match (h.from_stray, h.from_callback) {
                    (true, _) => "the STRAY's process tree",
                    (false, true) => "the callback's own process tree",
                    _ => "an unattributed process",
                };
                s.push_str(&format!("  marker URL requested at +{}ms by {who}: {} [{}]\n", h.ms, h.request, h.owner));
            }
        }
        s
    }
}

/// Watches the updater's `firefox.exe` children (the callback) and the
/// `firefox.exe` processes they start, from the updater's start, on a thread
/// polling every 20 ms: records them, their exits, and closes any message
/// box they show. `--callback-remote` (O13): also the stray's remote server
/// window and the marker URL requests.
pub struct CallbackWatch {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    shared: std::sync::Arc<std::sync::Mutex<CallbackInfo>>,
    stray: std::sync::Arc<std::sync::atomic::AtomicU32>,
    start: Instant,
    run: Option<String>,
    visible: Option<VisibleCtx>,
    thread: Option<thread::JoinHandle<()>>,
}

/// `--callback-visible` (SR-O12): what the watch needs to drive the callback.
pub struct VisibleCtx {
    pub install: PathBuf,
    /// `<run>/ffprofile` (the callback's profile).
    pub profile: PathBuf,
    pub run_dir: PathBuf,
}

impl CallbackWatch {
    pub fn start(updater_pid: u32, remote: Option<RemoteCtx>, visible: Option<VisibleCtx>) -> CallbackWatch {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };

        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(CallbackInfo::default()));
        let stray = Arc::new(AtomicU32::new(0));
        let start = Instant::now();
        let run = remote.as_ref().map(|r| r.run.clone());
        if let Some(r) = &remote {
            shared.lock().unwrap().remote = Some(RemoteInfo {
                url: marker_url(&r.run).unwrap_or_else(|e| format!("<no marker URL: {e}>")),
                ..RemoteInfo::default()
            });
        }
        let (stop2, shared2) = (stop.clone(), shared.clone());
        let visible_profile = visible.as_ref().map(|v| v.profile.clone());
        let thread = thread::spawn(move || {
            let mut handles: Vec<(u32, usize)> = Vec::new();
            let mut closed: Vec<usize> = Vec::new();
            let mut updater_h =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, updater_pid) } as usize;
            while !stop2.load(Ordering::Relaxed) {
                let ms = start.elapsed().as_millis() as u64;
                if updater_h != 0 {
                    let mut code = 0u32;
                    if unsafe { GetExitCodeProcess(updater_h as HANDLE, &mut code) } != 0 && code != 259 {
                        shared2.lock().unwrap().updater_exit_ms = Some(ms);
                        unsafe { CloseHandle(updater_h as HANDLE) };
                        updater_h = 0;
                    }
                }
                for (pid, ppid, name) in process_entries() {
                    if !name.eq_ignore_ascii_case("firefox.exe") || handles.iter().any(|(p, _)| *p == pid) {
                        continue;
                    }
                    let parent = if ppid == updater_pid {
                        None
                    } else if handles.iter().any(|(p, _)| *p == ppid) {
                        Some(ppid)
                    } else {
                        continue;
                    };
                    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
                    handles.push((pid, h as usize));
                    let mut info = shared2.lock().unwrap();
                    // SR-O12: the profile edits and records of a session
                    // launch, before Firefox reads the profile.
                    if let (Some(p), true) = (visible_profile.as_ref(), info.procs.is_empty()) {
                        info.adopt_pre = Some(crate::session_launch::adopt_pre(p, Instant::now(), std::time::SystemTime::now()));
                    }
                    info.procs.push(CallbackProc { pid, parent, seen_ms: ms, exit: None });
                    if let (Some(r), Some(ctx)) = (info.remote.as_mut(), remote.as_ref()) {
                        if r.servers.is_none() {
                            r.servers = Some(remote_servers(&ctx.install_dir));
                            r.console_before = Some(console_lines(&ctx.console));
                        }
                    }
                }
                for (pid, h) in &handles {
                    let mut info = shared2.lock().unwrap();
                    let Some(p) = info.procs.iter_mut().find(|p| p.pid == *pid) else { continue };
                    if p.exit.is_some() {
                        continue;
                    }
                    let mut code = 0u32;
                    if *h != 0 && unsafe { GetExitCodeProcess(*h as HANDLE, &mut code) } != 0 && code != 259 {
                        p.exit = Some((code as i32, ms));
                        if info.procs.iter().all(|p| p.exit.is_some()) {
                            if let (Some(r), Some(ctx)) = (info.remote.as_mut(), remote.as_ref()) {
                                r.servers_after = Some(remote_servers(&ctx.install_dir));
                                // Let the stray's handlers run and write first.
                                thread::sleep(Duration::from_millis(1000));
                                r.console_after = Some(console_lines(&ctx.console));
                            }
                        }
                        continue;
                    }
                    drop(info);
                    if let Some((hwnd, t)) = find_dialog(*pid) {
                        if !closed.contains(&hwnd) {
                            closed.push(hwnd);
                            shared2.lock().unwrap().dialogs.push((ms, t));
                        }
                        close_dialog(hwnd);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            for (_, h) in handles {
                if h != 0 {
                    unsafe { CloseHandle(h as HANDLE) };
                }
            }
            if updater_h != 0 {
                unsafe { CloseHandle(updater_h as HANDLE) };
            }
        });
        CallbackWatch { stop, shared, stray, start, run, visible, thread: Some(thread) }
    }

    /// `--callback-remote` (O13): the stray's pid, to attribute marker hits.
    pub fn set_stray(&self, pid: u32) {
        self.stray.store(pid, std::sync::atomic::Ordering::Relaxed);
    }

    /// After the updater exited: wait until every callback process exited
    /// (its message boxes closed by the thread) and none appeared for
    /// 500 ms, or none appeared within 3 s of this call, or `timeout`.
    /// Returns before the harness's teardown.
    pub fn settle(&self, timeout: Duration) {
        if let Some(v) = &self.visible {
            self.drive_visible(v);
        }
        let t0 = Instant::now();
        let mut quiet: Option<(Instant, usize)> = None;
        let how = loop {
            {
                let info = self.shared.lock().unwrap();
                let n = info.procs.len();
                if n > 0 && info.procs.iter().all(|p| p.exit.is_some()) {
                    match quiet {
                        Some((since, seen)) if seen == n => {
                            if since.elapsed() >= Duration::from_millis(500) {
                                break format!(
                                    "every callback process exited ({} ms after {})",
                                    since.duration_since(t0).as_millis(),
                                    if self.visible.is_some() {
                                        "the visible callback's drive (SR-O12)"
                                    } else {
                                        "the updater's exit"
                                    }
                                );
                            }
                        }
                        _ => quiet = Some((Instant::now(), n)),
                    }
                } else {
                    quiet = None;
                }
                if n == 0 && t0.elapsed() >= Duration::from_secs(3) {
                    break "no callback process seen within 3 s of the updater's exit".to_string();
                }
            }
            if t0.elapsed() >= timeout {
                let mut info = self.shared.lock().unwrap();
                info.killed = info.procs.iter().filter(|p| p.exit.is_none()).map(|p| p.pid).collect();
                break format!(
                    "timed out after {} s with {} callback process(es) still running (killed by the teardown)",
                    timeout.as_secs(),
                    info.killed.len()
                );
            }
            thread::sleep(Duration::from_millis(50));
        };
        self.shared.lock().unwrap().settle = how;
        // --callback-remote (O13): give a remoted command line time to reach
        // the stray's network before the teardown kills it.
        if let Some(run) = &self.run {
            let suffix = format!("/o13/{run}");
            let t1 = Instant::now();
            let got = loop {
                let hit = marker().ok().is_some_and(|m| {
                    m.hits.lock().unwrap().iter().any(|h| h.at >= self.start && h.path.ends_with(&suffix))
                });
                if hit || t1.elapsed() >= REMOTE_LINGER {
                    break hit;
                }
                thread::sleep(Duration::from_millis(100));
            };
            if let Some(r) = self.shared.lock().unwrap().remote.as_mut() {
                r.linger = if got {
                    format!("requested {} ms after the callback wait", t1.elapsed().as_millis())
                } else {
                    format!("not requested within {} s after the callback wait (the stray stayed alive)", REMOTE_LINGER.as_secs())
                };
            }
        }
    }

    /// SR-O12 `--callback-visible`: find the callback's browser process (the
    /// launcher's `firefox.exe` child that is not `-contentproc`; the
    /// launcher itself if it has only content processes, i.e. no launcher
    /// process) and drive it as a clean session launch
    /// (`session_launch::adopt_launch`): the seed's URLs from
    /// `<run>/session-seed.txt`, console `<run>/console-callback.txt`
    /// assembled from its MOZ_LOG files.
    fn drive_visible(&self, v: &VisibleCtx) {
        let t0 = Instant::now();
        let found = loop {
            let (launcher, children, launcher_exited) = {
                let info = self.shared.lock().unwrap();
                match info.procs.iter().find(|p| p.parent.is_none()) {
                    Some(l) => (
                        Some(l.pid),
                        info.procs.iter().filter(|p| p.parent == Some(l.pid)).map(|p| p.pid).collect::<Vec<_>>(),
                        l.exit.is_some(),
                    ),
                    None => (None, Vec::new(), false),
                }
            };
            let Some(l) = launcher else {
                if t0.elapsed() >= Duration::from_secs(3) {
                    break None;
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            let mut content = false;
            let mut browser = None;
            for c in &children {
                match crate::launch_tree::command_line_of(*c) {
                    Some(cl) if cl.to_lowercase().contains(" -contentproc") => content = true,
                    _ => {
                        browser = Some(*c);
                        break;
                    }
                }
            }
            if let Some(b) = browser {
                break Some((l, b, format!("launcher pid {l} -> browser pid {b} (driven)")));
            }
            if content {
                break Some((l, l, format!("pid {l} has only content processes: no launcher process, driven itself")));
            }
            if launcher_exited || t0.elapsed() >= Duration::from_secs(10) {
                break Some((l, l, format!("launcher pid {l}: no browser child seen (exited: {launcher_exited}), driven itself")));
            }
            thread::sleep(Duration::from_millis(20));
        };
        let Some((launcher, browser, note)) = found else {
            self.shared.lock().unwrap().visible_note = "no callback process seen within 3 s: nothing driven".to_string();
            return;
        };
        let Some(pre) = self.shared.lock().unwrap().adopt_pre.take() else {
            self.shared.lock().unwrap().visible_note = format!("{note}; no first-sight record: nothing driven");
            return;
        };
        let urls = crate::session::read_seed_urls(&v.run_dir.join("session-seed.txt"));
        let exit = callback_exit();
        let how = match exit {
            crate::session_launch::SessionExit::Clean => "closing it after its first recovery write".to_string(),
            crate::session_launch::SessionExit::CloseAfter(d) => format!("keeping it open, closing it {} s after its first sight (SR-O17)", d.as_secs()),
            crate::session_launch::SessionExit::Wait(d) => format!("keeping it open, killing it {} s after its first sight (SR-O17)", d.as_secs()),
            crate::session_launch::SessionExit::KillAfterWrite => "killing it at its first recovery write (SR-O17)".to_string(),
        };
        println!("    callback (visible, SR-O12): {note}; {how} ...");
        let ignore: Vec<u32> = if browser != launcher { vec![launcher] } else { Vec::new() };
        let run_dir = v.run_dir.clone();
        let merge = move |console: &Path| merge_callback_log(&run_dir, console);
        let launch =
            crate::session_launch::adopt_launch(&v.install, &v.profile, browser, &ignore, pre, &urls, exit, "callback", &merge);
        let mut info = self.shared.lock().unwrap();
        info.visible_note = note;
        info.session = Some(launch);
        println!("    callback (visible, SR-O12): {}", info.verdict_text());
    }

    pub fn finish(mut self) -> CallbackInfo {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let mut info = std::mem::take(&mut *self.shared.lock().unwrap());
        if let (Some(r), Some(run)) = (info.remote.as_mut(), self.run.as_ref()) {
            let stray = self.stray.load(std::sync::atomic::Ordering::Relaxed);
            r.stray_pid = (stray != 0).then_some(stray);
            let cb: Vec<u32> = info.procs.iter().map(|p| p.pid).collect();
            let suffix = format!("/o13/{run}");
            if let Ok(m) = marker() {
                for raw in m.hits.lock().unwrap().iter().filter(|h| h.at >= self.start && (h.path.ends_with(&suffix) || h.request.is_empty())) {
                    r.hits.push(RemoteHit {
                        ms: raw.at.duration_since(self.start).as_millis() as u64,
                        request: raw.request.clone(),
                        owner: if raw.chain.is_empty() {
                            "owner unknown".to_string()
                        } else {
                            raw.chain.iter().map(|(p, n)| format!("pid {p} {n}")).collect::<Vec<_>>().join(" < ")
                        },
                        from_stray: stray != 0 && raw.chain.iter().any(|(p, _)| *p == stray),
                        from_callback: raw.chain.iter().any(|(p, _)| cb.contains(p)),
                    });
                }
            }
        }
        info
    }
}

// --- --callback-remote (O13) ----------------------------------------------

/// How long the teardown waits, after the callback, for the marker URL.
const REMOTE_LINGER: Duration = Duration::from_secs(15);

static CALLBACK_REMOTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--callback-remote` (O13): set once, before the sweep. The stray runs
/// `--headless --profile ffprofile` and the callback `--profile ffprofile
/// <marker URL>` (no `--headless`: a headless Firefox never acts as a remote
/// client, `XREMain::XRE_mainStartup` sets `mDisableRemoteClient`), neither
/// with `--new-instance`, and `MOZ_NO_REMOTE` / `MOZ_NEW_INSTANCE` are
/// removed from the updater's (so the callback's) and the stray's
/// environment.
pub fn set_callback_remote(on: bool) {
    CALLBACK_REMOTE.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn callback_remote() -> bool {
    CALLBACK_REMOTE.load(std::sync::atomic::Ordering::Relaxed)
}

static CALLBACK_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--callback-visible` (SR-O12): set once, before the sweep. With
/// `--callback-profile same` the callback is forwarded `--new-instance
/// --profile ffprofile` (no `--headless`; `MOZ_NO_REMOTE=1` as before, in
/// the updater's environment), `SESSION_USER_JS` is added to the profile's
/// `user.js`, `MOZ_LOG` / `MOZ_LOG_FILE` give it a console, and the watch
/// drives it as a clean session launch (`CallbackWatch::drive_visible`).
pub fn set_callback_visible(on: bool) {
    CALLBACK_VISIBLE.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn callback_visible() -> bool {
    CALLBACK_VISIBLE.load(std::sync::atomic::Ordering::Relaxed)
}

static CALLBACK_EXIT: std::sync::Mutex<Option<crate::session_launch::SessionExit>> = std::sync::Mutex::new(None);

/// `--callback-exit` (SR-O17): set once, before the sweep. How the visible
/// callback's drive ends it (default `Clean`, SR-O12): `close<secs>` = kept
/// open, then `WM_CLOSE`; `wait<secs>` / `kill` = killed.
pub fn set_callback_exit(exit: crate::session_launch::SessionExit) {
    *CALLBACK_EXIT.lock().unwrap() = Some(exit);
}

fn callback_exit() -> crate::session_launch::SessionExit {
    CALLBACK_EXIT.lock().unwrap().unwrap_or(crate::session_launch::SessionExit::Clean)
}

/// SR-O12: the callback's console. `Dump` = every `dump()` (the SessionStore
/// logger's dump appender, `SESSION_USER_JS`) and chrome `console.*` output
/// on stdout (`Console::ExecuteDumpFunction`); `raw` = the bare messages;
/// `sync` = written at once (the process may be killed).
const CALLBACK_MOZ_LOG: &str = "raw,sync,Dump:5";
/// `MOZ_LOG_FILE` = `<run>/callback-log%PID`: the browser process writes
/// `callback-log-main.<pid>.moz_log`, content processes `-child.<pid>`.
const CALLBACK_LOG_STEM: &str = "callback-log%PID";

/// SR-O12: `<run>/callback-log-main.*.moz_log` (in mtime order: a Troubleshoot
/// Mode restart writes a second one) concatenated into `console`, the
/// module loader's `[SystemGlobal.Dump] ` prefix removed (so the lines read
/// as a `session_launch` console), then every `callback-log-*.moz_log`
/// (content processes' too) deleted.
fn merge_callback_log(run_dir: &Path, console: &Path) {
    let Ok(rd) = fs::read_dir(run_dir) else { return };
    let mut logs: Vec<(std::time::SystemTime, PathBuf, String)> = Vec::new();
    let mut all: Vec<PathBuf> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("callback-log-") && name.ends_with(".moz_log")) {
            continue;
        }
        all.push(e.path());
        if name.starts_with("callback-log-main.") {
            let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            logs.push((t, e.path(), name));
        }
    }
    logs.sort();
    let mut out = String::new();
    for (_, path, name) in &logs {
        let text = fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        out.push_str(&format!("== {name} (MOZ_LOG {CALLBACK_MOZ_LOG}) ==\n"));
        for line in text.lines() {
            out.push_str(line.strip_prefix("[SystemGlobal.Dump] ").unwrap_or(line));
            out.push('\n');
        }
    }
    if logs.is_empty() {
        out.push_str("(no callback-log-main.*.moz_log written: the callback's browser process never logged)\n");
    }
    let _ = fs::write(console, out);
    for p in all {
        let _ = fs::remove_file(p);
    }
}

fn run_name(run_dir: &Path) -> String {
    run_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The remoting environment of the updater (inherited by its callback) and
/// the stray: `MOZ_NO_REMOTE=1` as before, or, with `--callback-remote`,
/// nothing that disables remoting.
fn remote_env(cmd: &mut Command) {
    if callback_remote() {
        cmd.env_remove("MOZ_NO_REMOTE").env_remove("MOZ_NEW_INSTANCE");
    } else {
        cmd.env("MOZ_NO_REMOTE", "1");
    }
}

/// The stray (the harness's mid-update launch on `ffprofile/`):
/// `firefox_command`, or with `--callback-remote` the same without
/// `--new-instance` / `MOZ_NO_REMOTE`. Still `--headless`: that only
/// disables the remote *client*; `StartupServer` runs regardless. Its
/// console (chrome JS console messages and `dump()` on stdout, prefs added
/// to `user.js`) goes to `<run>/stray-console.txt`, to see what it did with
/// a remoted command line.
fn stray_command(firefox: &Path, install_dir: &Path, profile_dir: &Path) -> Command {
    if !callback_remote() {
        return firefox_command(firefox, install_dir, profile_dir);
    }
    let user_js = profile_dir.join("user.js");
    let mut js = fs::read_to_string(&user_js).unwrap_or_default();
    if !js.contains(STRAY_CONSOLE_PREFS) {
        js.push_str(STRAY_CONSOLE_PREFS);
        let _ = fs::write(&user_js, js);
    }
    let console = profile_dir.parent().map(|d| d.join("stray-console.txt")).and_then(|p| fs::File::create(p).ok());
    let mut cmd = Command::new(firefox);
    cmd.current_dir(install_dir).args(["--headless", "--profile", &profile_dir.to_string_lossy()]);
    match console.as_ref().and_then(|f| Some((f.try_clone().ok()?, f.try_clone().ok()?))) {
        Some((out, err)) => cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err)),
        None => cmd.stdout(Stdio::null()).stderr(Stdio::null()),
    };
    remote_env(&mut cmd);
    cmd
}

/// `--callback-remote` (O13): the stray's chrome console on stdout.
const STRAY_CONSOLE_PREFS: &str = "// --callback-remote (O13): the stray's console on stdout.\r\n\
user_pref(\"devtools.console.stdout.chrome\", true);\r\n\
user_pref(\"browser.dom.window.dump.enabled\", true);\r\n";

struct MarkerHitRaw {
    at: Instant,
    path: String,
    request: String,
    /// The connecting process and its ancestors, taken at accept time.
    chain: Vec<(u32, String)>,
}

struct Marker {
    port: u16,
    hits: std::sync::Arc<std::sync::Mutex<Vec<MarkerHitRaw>>>,
}

static MARKER: std::sync::OnceLock<Result<Marker, String>> = std::sync::OnceLock::new();
/// `--marker-port <P>` (SR-B2): the fixed port the marker binds (0 = ephemeral).
static MARKER_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// `--marker-port <P>` (SR-B2): bind `P` instead of an ephemeral port. Must
/// be called before the first `marker()`.
pub fn set_marker_port(port: u16) {
    MARKER_PORT.store(port, std::sync::atomic::Ordering::SeqCst);
}

/// A loopback HTTP listener (started once per harness process) that
/// records every request with the owning process of the connection: a
/// browser that runs the callback's command line loads the marker URL.
fn marker() -> Result<&'static Marker, String> {
    MARKER
        .get_or_init(|| {
            let want = MARKER_PORT.load(std::sync::atomic::Ordering::SeqCst);
            let l = std::net::TcpListener::bind(("127.0.0.1", want)).map_err(|e| {
                if want != 0 {
                    format!("marker listener: --marker-port {want}: {e}")
                } else {
                    format!("marker listener: {e}")
                }
            })?;
            let port = l.local_addr().map_err(|e| format!("marker listener: {e}"))?.port();
            let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let h2 = hits.clone();
            thread::spawn(move || {
                for stream in l.incoming() {
                    let Ok(mut s) = stream else { continue };
                    let at = Instant::now();
                    let chain = s
                        .peer_addr()
                        .ok()
                        .and_then(|a| tcp_owner_pid(a.port(), port))
                        .map(owner_chain)
                        .unwrap_or_default();
                    let h3 = h2.clone();
                    thread::spawn(move || {
                        use std::io::{Read, Write};
                        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 2048];
                        loop {
                            match s.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
                                        break;
                                    }
                                }
                            }
                        }
                        let text = String::from_utf8_lossy(&buf);
                        let request = text.lines().next().unwrap_or("").to_string();
                        let path = request.split(' ').nth(1).unwrap_or("").to_string();
                        let body = marker_body(&path);
                        // SR-B3: a session marker must not be cached, or a
                        // restored tab loads it from the HTTP cache (session
                        // history loads prefer the cache) and never hits.
                        let no_store = if path.starts_with(crate::session::SEED_PATH_PREFIX) {
                            "Cache-Control: no-store\r\n"
                        } else {
                            ""
                        };
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{no_store}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        h3.lock().unwrap().push(MarkerHitRaw { at, path, request, chain });
                    });
                }
            });
            Ok(Marker { port, hits })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// The page served for `path`: a session marker (SR-B2,
/// `/bug1681745-repro/session/<run>/<i>`) is titled `seed <i>`, anything
/// else is the O13 marker.
fn marker_body(path: &str) -> String {
    match path.strip_prefix(crate::session::SEED_PATH_PREFIX) {
        Some(rest) => {
            let i = rest.split(['?', '#']).next().unwrap_or(rest).rsplit('/').next().unwrap_or("");
            let i: String = i.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect();
            format!("<!DOCTYPE html><title>seed {i}</title>bug1681745-repro session marker {i}")
        }
        None => "<!DOCTYPE html><title>bug1681745-repro O13 marker</title>O13 marker".to_string(),
    }
}

/// The marker listener's port (starts it if needed).
pub fn marker_port() -> Result<u16, String> {
    Ok(marker()?.port)
}

/// One marker request (SR-B2): when it arrived, its path, and the connecting
/// process chain ("pid N name < ...").
pub struct MarkerHit {
    pub at: Instant,
    pub path: String,
    pub owner: String,
}

/// Marker requests since `since` whose path starts with `prefix`.
pub fn marker_hits(prefix: &str, since: Instant) -> Vec<MarkerHit> {
    let Ok(m) = marker() else { return Vec::new() };
    let hits = m.hits.lock().unwrap();
    hits.iter()
        .filter(|h| h.at >= since && h.path.starts_with(prefix))
        .map(|h| MarkerHit {
            at: h.at,
            path: h.path.clone(),
            owner: if h.chain.is_empty() {
                "owner unknown".to_string()
            } else {
                h.chain.iter().map(|(p, n)| format!("pid {p} {n}")).collect::<Vec<_>>().join(" < ")
            },
        })
        .collect()
}

/// `http://127.0.0.1:<port>/bug1681745-repro/o13/<run>`.
fn marker_url(run: &str) -> Result<String, String> {
    Ok(format!("http://127.0.0.1:{}/bug1681745-repro/o13/{run}", marker()?.port))
}

/// The pid owning the IPv4 TCP connection from `client_port` to
/// `server_port` (GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL).
fn tcp_owner_pid(client_port: u16, server_port: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL};
    let mut size = 0u32;
    unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, 2, TCP_TABLE_OWNER_PID_ALL, 0) };
    for _ in 0..4 {
        // MIB_TCPTABLE_OWNER_PID: dwNumEntries, then rows of 6 DWORDs (state,
        // local addr, local port, remote addr, remote port, owning pid); the
        // ports are in network byte order in the low 16 bits.
        let mut buf = vec![0u32; size as usize / 4 + 256];
        let mut sz = (buf.len() * 4) as u32;
        let r = unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut sz, 0, 2, TCP_TABLE_OWNER_PID_ALL, 0) };
        if r == 122 {
            size = sz;
            continue;
        }
        if r != 0 {
            return None;
        }
        let n = buf[0] as usize;
        return (0..n)
            .filter_map(|i| buf.get(1 + i * 6..1 + i * 6 + 6))
            .find(|row| {
                u16::from_be((row[2] & 0xffff) as u16) == client_port && u16::from_be((row[4] & 0xffff) as u16) == server_port
            })
            .map(|row| row[5]);
    }
    None
}

/// The non-empty lines of the stray's console file (none if unreadable).
fn console_lines(path: &Path) -> Vec<String> {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).lines().map(str::trim_end).filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// `pid` and its ancestors (up to 6), with their exe names.
fn owner_chain(pid: u32) -> Vec<(u32, String)> {
    let procs = process_entries();
    let mut chain = Vec::new();
    let mut cur = pid;
    while chain.len() < 6 && !chain.iter().any(|(p, _)| *p == cur) {
        let Some((_, ppid, name)) = procs.iter().find(|(p, _, _)| *p == cur) else { break };
        chain.push((cur, name.clone()));
        cur = *ppid;
    }
    chain
}

/// The `Mozilla_*_RemoteWindow` message windows (hidden, top-level: the
/// nsWinRemoteServer of a running Firefox) whose owner runs from under
/// `install_dir`: "class (pid N, image path)".
fn remote_servers(install_dir: &Path) -> Vec<String> {
    use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId};

    unsafe extern "system" fn top(h: HWND, l: LPARAM) -> BOOL {
        let out = &mut *(l as *mut Vec<(String, u32)>);
        let mut buf = [0u16; 512];
        let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if class.starts_with("Mozilla_") && class.ends_with("_RemoteWindow") {
            let mut owner = 0u32;
            GetWindowThreadProcessId(h, &mut owner);
            out.push((class, owner));
        }
        1
    }
    let mut found: Vec<(String, u32)> = Vec::new();
    unsafe {
        EnumWindows(Some(top), &mut found as *mut Vec<(String, u32)> as LPARAM);
    }
    let dir = install_dir.to_string_lossy().to_lowercase();
    found
        .into_iter()
        .filter_map(|(class, pid)| {
            let image = unsafe {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if h.is_null() {
                    return None;
                }
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
                CloseHandle(h);
                if !ok {
                    return None;
                }
                String::from_utf16_lossy(&buf[..len as usize])
            };
            image.to_lowercase().starts_with(&dir).then(|| format!("{class} (pid {pid}, {image})"))
        })
        .collect()
}

/// Every process: `(pid, parent pid, exe file name)` (one Toolhelp snapshot).
pub(crate) fn process_entries() -> Vec<(u32, u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n])));
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// Kill `firefox.exe` and `crashreporter.exe` processes whose image path is under `install_dir`.
/// Returns `true` if a crash client was found (indicates Firefox had a startup crash); a
/// `CrashManager` helper (`--ping-cleanup`, `--send-ping`, `--analyze`, SR-O23) is killed too,
/// printed, and not counted.
pub(crate) fn kill_firefox_in(install_dir: &Path) -> bool {
    let t = teardown_in(install_dir);
    for h in &t.helpers {
        println!("  SR-O23: crashreporter.exe {h} killed by the teardown, not counted as a crash");
    }
    t.crash
}

/// `kill_firefox_in`'s result.
pub(crate) struct Teardown {
    /// A crash client (`crashreporter.exe <dump>`) was found.
    pub crash: bool,
    /// The `crashreporter.exe` helpers found (`crash_report::ClientKind::label`).
    pub helpers: Vec<String>,
}

/// `kill_firefox_in`, with the helpers returned instead of printed.
pub(crate) fn teardown_in(install_dir: &Path) -> Teardown {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    // SR-O15: an absolute path (a relative one, e.g. `--relaunch work/<run>`, matched no image path).
    let install_dir = std::path::absolute(install_dir).unwrap_or_else(|_| install_dir.to_path_buf());
    let dir_lower = install_dir.to_string_lossy().to_lowercase();
    let mut crashreporter_found = false;
    let mut helpers = Vec::new();

    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Teardown { crash: false, helpers };
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let nul = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..nul]);
                let name_str = name.to_string_lossy();
                let is_crashreporter = name_str.eq_ignore_ascii_case("crashreporter.exe");
                if name_str.eq_ignore_ascii_case("firefox.exe") || is_crashreporter {
                    let handle = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                        0,
                        entry.th32ProcessID,
                    );
                    if !handle.is_null() {
                        let mut buf = [0u16; 1024];
                        let mut len = buf.len() as u32;
                        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0 {
                            let path = OsString::from_wide(&buf[..len as usize]);
                            if path.to_string_lossy().to_lowercase().starts_with(&dir_lower) {
                                if is_crashreporter {
                                    // SR-O23: read before the kill.
                                    let cmdline = crate::launch_tree::command_line_of(entry.th32ProcessID);
                                    let kind = crate::crash_report::client_kind(cmdline.as_deref());
                                    if kind.is_crash() {
                                        crashreporter_found = true;
                                    } else {
                                        helpers.push(kind.label().to_string());
                                    }
                                }
                                let _ = TerminateProcess(handle, 1);
                            }
                        }
                        CloseHandle(handle);
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    // SR-O22: the crash report the killed client moved into pending\
    // (SR-O23: the isolated one) goes to work\crash-reports\.
    if crashreporter_found {
        for line in crate::crash_report::contain_pending("teardown") {
            println!("  {line}");
        }
    }
    Teardown { crash: crashreporter_found, helpers }
}

/// Remove Windows startup registrations (Run keys + scheduled tasks) that
/// Firefox created from paths under `dir`. Scoped to `dir` so it never
/// touches the user's real Firefox install.
pub fn cleanup_firefox_registrations(dir: &Path) {
    let dir_lower = dir.to_string_lossy().to_lowercase();

    // 1. HKCU\...\Run — Firefox registers "Mozilla-Firefox-<hash>" entries
    //    with "<install>\firefox.exe -os-autostart".
    if let Ok(output) = Command::new("reg")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(idx) = trimmed.find("REG_SZ") {
                let name = trimmed[..idx].trim();
                let value = trimmed[idx + "REG_SZ".len()..].trim();
                if name.starts_with("Mozilla-Firefox-")
                    && value.to_lowercase().contains(&dir_lower)
                {
                    let _ = Command::new("reg")
                        .args([
                            "delete",
                            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                            "/v", name, "/f",
                        ])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    // 2. Scheduled tasks — Firefox registers "Firefox Background Update ...
    //    <hash>" and "Firefox Default Browser Agent <hash>" under \Mozilla\.
    if let Ok(output) = Command::new("schtasks")
        .args(["/Query", "/TN", r"\Mozilla\", "/V", "/FO", "LIST"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut current_task = String::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if let Some(name) = trimmed.strip_prefix("TaskName:") {
                current_task = name.trim().to_string();
            } else if let Some(cmd) = trimmed.strip_prefix("Task To Run:") {
                if cmd.trim().to_lowercase().contains(&dir_lower)
                    && !current_task.is_empty()
                {
                    let _ = Command::new("schtasks")
                        .args(["/Delete", "/TN", &current_task, "/F"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }
}

pub(crate) fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    copy_tree_filtered(src, dst, &|_| true)
}

/// `copy_tree`, copying only entries whose file name passes `keep`.
fn copy_tree_filtered(src: &Path, dst: &Path, keep: &dyn Fn(&str) -> bool) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read entry: {e}"))?;
        if !keep(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type().map_err(|e| format!("file_type: {e}"))?;
        if ty.is_dir() {
            copy_tree_filtered(&from, &to, keep)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn last_nonempty_line(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    content.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string())
}

pub(crate) fn find_backups(install_dir: &Path) -> Result<Vec<String>, String> {
    Ok(list_files(install_dir)?
        .into_iter()
        .filter(|rel| rel.ends_with(".moz-backup"))
        .collect())
}

pub(crate) fn find_drafts(install_dir: &Path) -> Result<Vec<String>, String> {
    Ok(list_files(install_dir)?
        .into_iter()
        .filter(|rel| rel.ends_with(".moz-draft"))
        .collect())
}

pub struct InterruptResult {
    pub exit: i32,
    pub status: String,
    pub drafts: Vec<String>,
    pub backups: Vec<String>,
    pub tobedeleted: bool,
    pub last_log_line: String,
    pub updater_finished: bool,
}

/// Start `updater.exe` on a non-staged update, wait for the EXECUTE phase,
/// then kill it mid-update. Returns details about the interrupted state.
pub fn interrupt_update(
    install_base: &Path,
    mar_file: &Path,
    run_dir: &Path,
    custom_updater: Option<&Path>,
    callback: Option<CallbackProfile>,
) -> Result<InterruptResult, String> {
    let install_dir = run_dir.join("install");
    let patch_dir = run_dir.join("patch");
    let profile_dir = run_dir.join("ffprofile");
    // SR-O6: the callback and the verify launch cannot update themselves.
    let _update_lock = crate::update_lock::hold(&install_dir);

    if run_dir.exists() {
        fs::remove_dir_all(run_dir).map_err(|e| format!("clean {}: {e}", run_dir.display()))?;
    }
    copy_tree(install_base, &install_dir)?;

    if let Some(src) = custom_updater {
        let dst = install_dir.join("updater-custom.exe");
        fs::copy(src, &dst).map_err(|e| format!("copy custom updater: {e}"))?;
    }

    fs::create_dir_all(&patch_dir).map_err(|e| format!("create patch dir: {e}"))?;
    fs::copy(mar_file, patch_dir.join("update.mar")).map_err(|e| format!("stage update.mar: {e}"))?;
    fs::write(patch_dir.join("update.status"), b"pending")
        .map_err(|e| format!("write update.status: {e}"))?;
    fs::create_dir_all(install_dir.join("updating")).map_err(|e| format!("create updating\\: {e}"))?;

    if callback.is_some() {
        fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {e}"))?;
        write_harness_user_js(&profile_dir)?;
    }

    let updater_exe = if custom_updater.is_some() {
        install_dir.join("updater-custom.exe")
    } else {
        install_dir.join("updater.exe")
    };
    let firefox = install_dir.join("firefox.exe");
    if !updater_exe.exists() {
        return Err(format!("updater not found: {}", updater_exe.display()));
    }

    let mut args: Vec<String> = vec![
        "3".into(),
        patch_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        install_dir.to_string_lossy().into_owned(),
        "first".into(),
        "0".into(),
    ];
    if let Some(mode) = callback {
        push_callback_args(&mut args, &install_dir, &firefox, run_dir, mode)?;
    }

    println!("    starting updater.exe ...");
    let mut proc = Command::new(&updater_exe)
        .current_dir(&install_dir)
        .args(&args)
        .env("MOZ_NO_REMOTE", "1")
        .spawn()
        .map_err(|e| format!("start updater: {e}"))?;

    let update_log = patch_dir.join("update.log");
    let start = Instant::now();
    let mut updater_finished = false;
    let mut exit = -1i32;

    // Wait for the DRAFT phase in update.log — introduced by bug 2060275 as
    // the phase where .moz-draft files are written while originals stay intact.
    loop {
        if start.elapsed() > Duration::from_secs(120) {
            break;
        }
        match proc.try_wait() {
            Ok(Some(s)) => {
                updater_finished = true;
                exit = s.code().unwrap_or(-1);
                break;
            }
            Ok(None) => {}
            Err(e) => return Err(format!("poll updater: {e}")),
        }
        if let Some(line) = last_nonempty_line(&update_log) {
            if line.contains("DRAFT PATCH xul.dll") {
                break;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }

    if !updater_finished {
        // Disk thrashing to slow the updater and widen the window until xul.dll is drafted.
        let thrash_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thrash_dir = run_dir.to_path_buf();
        let thrash_handles: Vec<_> = (0..4)
            .map(|i| {
                let stop = thrash_stop.clone();
                let dir = thrash_dir.clone();
                thread::spawn(move || disk_thrash(i, &dir, &stop))
            })
            .collect();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if Instant::now() > deadline {
                break;
            }
            match proc.try_wait() {
                Ok(Some(s)) => {
                    updater_finished = true;
                    exit = s.code().unwrap_or(-1);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    thrash_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    for h in thrash_handles { let _ = h.join(); }
                    return Err(format!("poll updater: {e}"));
                }
            }
            if install_dir.join("xul.dll.moz-draft").exists() {
                thread::sleep(Duration::from_millis(100));
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        if !updater_finished {
            println!("    killing updater.exe ...");
            kill_tree(proc.id());
            let _ = proc.wait();
        }

        thrash_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for h in thrash_handles {
            let _ = h.join();
        }
    }

    if callback.is_some() {
        kill_firefox_in(&install_dir);
        cleanup_firefox_registrations(&install_dir);
    }

    let status = fs::read_to_string(patch_dir.join("update.status"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "<missing>".to_string());

    if let Ok(log) = fs::read(patch_dir.join("update.log")) {
        let _ = fs::write(run_dir.join("update.log"), log);
    }

    let last_log_line = last_nonempty_line(&update_log)
        .unwrap_or_else(|| "<no log>".to_string());
    let drafts = find_drafts(&install_dir)?;
    let backups = find_backups(&install_dir)?;
    let tobedeleted = install_dir.join("tobedeleted").exists();

    Ok(InterruptResult {
        exit,
        status,
        drafts,
        backups,
        tobedeleted,
        last_log_line,
        updater_finished,
    })
}

pub struct ApplyResult {
    pub exit: i32,
    pub status: String,
}

/// Run `updater.exe` to completion on an existing install tree (no racing, no killing).
pub fn apply_update(
    install_dir: &Path,
    mar_file: &Path,
    patch_dir: &Path,
    custom_updater: Option<&Path>,
) -> Result<ApplyResult, String> {
    if patch_dir.exists() {
        fs::remove_dir_all(patch_dir).map_err(|e| format!("clean {}: {e}", patch_dir.display()))?;
    }
    fs::create_dir_all(patch_dir).map_err(|e| format!("create patch dir: {e}"))?;
    fs::copy(mar_file, patch_dir.join("update.mar")).map_err(|e| format!("stage update.mar: {e}"))?;
    fs::write(patch_dir.join("update.status"), b"pending")
        .map_err(|e| format!("write update.status: {e}"))?;
    let _ = fs::create_dir_all(install_dir.join("updating"));

    let updater_exe = if custom_updater.is_some() {
        install_dir.join("updater-custom.exe")
    } else {
        install_dir.join("updater.exe")
    };
    if !updater_exe.exists() {
        return Err(format!("updater not found: {}", updater_exe.display()));
    }

    let args = [
        "3",
        &*patch_dir.to_string_lossy(),
        &*install_dir.to_string_lossy(),
        &*install_dir.to_string_lossy(),
        "first",
        "0",
    ];

    let mut proc = Command::new(&updater_exe)
        .current_dir(install_dir)
        .args(args)
        .spawn()
        .map_err(|e| format!("start updater: {e}"))?;

    let exit = wait_with_timeout(&mut proc, Duration::from_secs(120))
        .unwrap_or_else(|| {
            let _ = proc.kill();
            -1
        });

    let status = fs::read_to_string(patch_dir.join("update.status"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "<missing>".to_string());

    Ok(ApplyResult { exit, status })
}

fn list_files(dir: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read entry: {e}"))?;
        let path = entry.path();
        let ty = entry.file_type().map_err(|e| format!("file_type: {e}"))?;
        if ty.is_dir() {
            walk(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("strip prefix: {e}"))?
                .to_string_lossy()
                .replace('/', "\\");
            out.push(rel);
        }
    }
    Ok(())
}


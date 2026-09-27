//! The update.log signature of a restored stale `.moz-backup` (G2).
//!
//! A failed update runs `Finish` for every action, executed or not, and each
//! `Finish` calls `backup_restore(FILE)`. For an action whose `Execute` never
//! ran, this run made no `FILE.moz-backup`, so `backup_restore` normally logs
//! `backup_restore: backup file doesn't exist: FILE.moz-backup`. When that line
//! is missing, a `FILE.moz-backup` was there anyway (left by an older failed
//! update) and was renamed over FILE: a successful restore logs nothing.
//!
//! Rule, per file: a `FINISH <ADD|PATCH|REMOVEFILE> FILE` line with no
//! `EXECUTE ... FILE` line before it (in the same updater session) and no
//! "doesn't exist" line for `FILE.moz-backup` between it and the next `FINISH`
//! line. The window matters: in D7c, `FINISH ADD firefox.exe` restores and the
//! later `FINISH REMOVEFILE firefox.exe` then logs "doesn't exist".
//!
//! A `rename_file` failure for FILE (or `FILE.moz-backup`) in that window means
//! the stale backup was there but could not be renamed over FILE (pre-fix
//! updater, FILE a running image, G13-run): reported as a failed restore, not
//! a hit.
//!
//! An updater with the B1 fix (H7-run) only restores the backups that its
//! own `backup_create` made, and logs `backup_restore: not restoring a backup
//! that this run did not create: FILE.moz-backup` for any other: reported as
//! a refused restore, not a hit.
//!
//! Forward-order swap (H5-run, M13): pre-fix (155 and older) updaters
//! run `Finish` in manifest order. With a MAR line `remove "FILE.moz-backup"`
//! ahead of FILE's action, a failure after FILE's action executed makes the
//! `remove`'s `FINISH REMOVEFILE FILE.moz-backup` rename the stale backup
//! (moved aside as `FILE.moz-backup.moz-backup`) back over the backup this
//! run made of FILE, and FILE's own `FINISH` then restores the stale one. Rule:
//! in a failed session, an executed `FINISH REMOVEFILE FILE.moz-backup` whose
//! restore worked (no "doesn't exist" line for `FILE.moz-backup.moz-backup`,
//! no rename failure in its window), followed by an executed `FINISH ... FILE`
//! whose restore worked too. A hit with `via` set. In reverse order (156+) the
//! `remove`'s `FINISH` comes after FILE's, which is then restored from this
//! run's own backup: no hit. H6-run (M17): no swap either when FILE's
//! action was executed *before* the `remove`'s `EXECUTE` (a complete MAR's
//! precomplete `REMOVEFILE firefox.exe` ahead of MC's inserted line):
//! `backup_create(FILE)` had already replaced any stale backup with this
//! run's own, so the `remove` moved and its `FINISH` put back this run's
//! backup, and FILE's restore is a genuine rollback.
//!
//! J1 (MX's slot pair): a FILE's identity ignores trailing spaces and dots
//! (`win_ident`: the alias `"firefox.exe "` is logged as `firefox.exe ` and
//! opens `firefox.exe`), and a hit is reported under it. But the backup of an
//! action is named from the logged name (`firefox.exe .moz-backup`), so the
//! "doesn't exist" line, the executed set and the swap rule use the name as
//! logged: restoring L (the alias backup) is this run's own restore only when
//! the alias's own `EXECUTE` ran, and an executed plain `firefox.exe` says
//! nothing about the alias (or back). A skipped `add-if` / `add-if-not`
//! (test failed at Prepare) logs nothing at all (no PREPARE/DRAFT/EXECUTE/
//! FINISH line), so it can never be a hit.
//!
//! Staged updates never create or restore backups (`sStagedUpdate`), so a
//! session whose WORKING DIRECTORY differs from its INSTALLATION DIRECTORY is
//! skipped. Pure: file reads only.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Strip the `YYYY-MM-DD HH:MM:SS+ZZZZ: ` prefix of an update.log line (older
/// updaters write no timestamp; such lines are returned trimmed).
pub fn log_msg(line: &str) -> &str {
    let l = line.trim().trim_start_matches('\u{feff}');
    if l.starts_with(|c: char| c.is_ascii_digit()) {
        if let Some((_, m)) = l.split_once(": ") {
            return m;
        }
    }
    l
}

/// `log_msg` keeping trailing spaces (J1: MX's alias slot `"firefox.exe "` is
/// logged as `EXECUTE ADD firefox.exe ` with the space at the end of the line).
fn log_msg_raw(line: &str) -> &str {
    let l = line.trim_end_matches(['\r', '\n']).trim_start().trim_start_matches('\u{feff}');
    if l.starts_with(|c: char| c.is_ascii_digit()) {
        if let Some((_, m)) = l.split_once(": ") {
            return m;
        }
    }
    l
}

/// The Win32 identity of an install-relative name (J1): the updater builds
/// paths without a `\\?\` prefix, so Win32 strips trailing spaces and dots
/// from the last component (`"firefox.exe "` opens `firefox.exe`). Backup and
/// draft names are formed from the name as written, so they differ
/// (`firefox.exe .moz-backup`).
pub fn win_ident(name: &str) -> &str {
    name.trim_end_matches([' ', '.'])
}

/// One flagged `FINISH` line.
#[derive(Clone, Debug)]
pub struct Hit {
    /// Install-relative file: its Win32 identity (`win_ident` of the logged
    /// name; J1).
    pub file: String,
    /// The name as logged (J1: `firefox.exe ` for MX's alias slot, whose
    /// backup is `firefox.exe .moz-backup`); equal to `file` otherwise.
    pub logged: String,
    /// 1-based line number in the log.
    pub line_no: usize,
    /// The `FINISH` line, without its timestamp.
    pub finish: String,
    /// The session's failure phase line (see `LogScan::failure`).
    pub failure: Option<String>,
    /// Forward-order swap hits: the earlier `FINISH REMOVEFILE FILE.moz-backup`
    /// line (with its line number) that put the stale backup back.
    pub via: Option<String>,
}

impl Hit {
    /// The `FINISH` line, with the swap's `via` line if any.
    pub fn describe(&self) -> String {
        let alias = if self.logged != self.file {
            format!(" [alias slot {:?}: backup {:?}]", self.logged, format!("{}.moz-backup", self.logged))
        } else {
            String::new()
        };
        match &self.via {
            Some(v) => format!("{}{alias} (forward-order swap, after {v})", self.finish.trim_end()),
            None => format!("{}{alias}", self.finish.trim_end()),
        }
    }
}

/// Result of scanning one update.log.
#[derive(Clone, Debug, Default)]
pub struct LogScan {
    /// Hits, `firefox.exe` first, then in log order.
    pub hits: Vec<Hit>,
    /// Unexecuted `FINISH` lines whose restore of a stale `FILE.moz-backup`
    /// failed (`rename_file` error in the window): a stale backup was
    /// present but is still there. Not hits.
    pub failed_restores: Vec<Hit>,
    /// Unexecuted `FINISH` lines whose restore a B1-patched updater refused
    /// (`backup_restore: not restoring a backup that this run did not
    /// create: FILE.moz-backup`, H7-run): a stale backup was present and
    /// stays under its name. Not hits.
    pub refused_restores: Vec<Hit>,
    pub finish_lines: usize,
    /// Updater sessions (`PATCH DIRECTORY` lines; at least 1 if the log is non-empty).
    pub sessions: usize,
    /// Staged sessions, skipped.
    pub staged_sessions: usize,
    /// Last failure phase in the log: the last `DRAFT`/`EXECUTE` line before
    /// `### draft failed` / `### execution failed`, with that marker.
    pub failure: Option<String>,
}

impl LogScan {
    /// Multi-line summary (newline-terminated), for the sweep report and the snapshot files.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let staged = if self.staged_sessions > 0 {
            format!(", {} staged session(s) skipped", self.staged_sessions)
        } else {
            String::new()
        };
        if self.hits.is_empty() {
            s.push_str(&format!(
                "log signature (stale .moz-backup restore): none ({} FINISH lines{staged})\n",
                self.finish_lines
            ));
        } else {
            s.push_str(&format!(
                "log signature (stale .moz-backup restore): {} HIT(S) ({} FINISH lines{staged}); failure phase: {}\n",
                self.hits.len(),
                self.finish_lines,
                self.failure.as_deref().unwrap_or("(no ### failed marker)")
            ));
            for h in &self.hits {
                s.push_str(&format!("  SIGNATURE {}: line {}: {}\n", h.file, h.line_no, h.describe()));
            }
        }
        for h in &self.failed_restores {
            s.push_str(&format!(
                "  stale backup present, restore FAILED (not a hit) {}: line {}: {}\n",
                h.file, h.line_no, h.finish
            ));
        }
        for h in &self.refused_restores {
            s.push_str(&format!(
                "  stale backup present, restore REFUSED by the updater (B1, not a hit) {}: line {}: {}\n",
                h.file, h.line_no, h.finish
            ));
        }
        s
    }
}

/// Whether the lines after an unexecuted `FINISH FILE` (up to the next
/// `FINISH`) show `backup_restore(FILE)`'s `rename_file` failing: FILE could
/// not be removed and was not moved out of the way either (pre-fix updaters
/// have no `remove_on_reboot` fallback there; post-fix ones log
/// `remove_on_reboot: file will be removed ...` / `failed to schedule ...`
/// once the move worked, and `failed to move file out of the way` if not), or
/// `FILE.moz-backup` itself could not be renamed.
fn restore_failed(window: &[&str], file: &str) -> bool {
    // By Win32 identity (J1): the log trims the alias's trailing space.
    let ends = |p: &str, suffix: &str| {
        let p = win_ident(p.trim()).replace('\\', "/").to_ascii_lowercase();
        p.ends_with(&format!("/{}", win_ident(suffix).replace('\\', "/").to_ascii_lowercase()))
    };
    let path_of = |msg: &str, prefix: &str| msg.strip_prefix(prefix).map(|p| p.split(", err:").next().unwrap_or(p).to_string());
    let mut dest_failed = false;
    for &m in window {
        if let Some(p) = path_of(m, "rename_file: destination file exists and could not be removed: ") {
            dest_failed |= ends(&p, file);
        }
        if let Some(p) = path_of(m, "remove_on_reboot: failed to move file out of the way: ") {
            if ends(&p, file) {
                return true;
            }
        }
        for moved in ["remove_on_reboot: file will be removed on OS reboot: ", "remove_on_reboot: failed to schedule OS reboot removal of file: "] {
            if path_of(m, moved).is_some_and(|p| ends(&p, file)) {
                dest_failed = false;
            }
        }
        if let Some(rest) = m.strip_prefix("rename_file: failed to rename file - src: ") {
            if ends(rest.split(", dst:").next().unwrap_or(rest), &format!("{file}.moz-backup")) {
                return true;
            }
        }
    }
    dest_failed
}

/// `FINISH`/`EXECUTE` action types that go through `backup_finish`. `msg`
/// comes from `log_msg_raw`, so the file keeps any trailing space (J1: MX's
/// alias slot `firefox.exe `, a different action with a different backup
/// from `firefox.exe`).
fn action_file<'a>(msg: &'a str, verb: &str) -> Option<&'a str> {
    let rest = msg.strip_prefix(verb)?.strip_prefix(' ')?;
    let (kind, file) = rest.split_once(' ')?;
    let file = file.trim_start();
    (matches!(kind, "ADD" | "PATCH" | "REMOVEFILE") && !file.trim().is_empty()).then_some(file)
}

/// Scan update.log text.
pub fn scan_text(text: &str) -> LogScan {
    let msgs: Vec<&str> = text.lines().map(log_msg).collect();
    let raws: Vec<&str> = text.lines().map(log_msg_raw).collect();
    let mut out = LogScan::default();
    let mut executed: HashSet<&str> = HashSet::new();
    let mut install_dir: Option<&str> = None;
    let mut staged = false;
    let mut last_step: Option<&str> = None;
    let mut session_failure: Option<String> = None;
    let mut pending: Vec<Hit> = Vec::new();
    // Forward-order swap: FILE -> the `FINISH REMOVEFILE FILE.moz-backup`
    // line (text, 1-based number) whose restore put the stale backup back.
    let mut swapped: Vec<(String, String)> = Vec::new();
    // H6-run: FILEs (lowercase) whose `REMOVEFILE FILE.moz-backup` executed
    // after FILE's own action: the backup it moved was this run's.
    let mut own_moved: HashSet<String> = HashSet::new();
    if !msgs.is_empty() {
        out.sessions = 1;
    }
    let mut seen_session_start = false;

    // Hits are only known once the next FINISH (or end of log) is reached;
    // the failure phase is attached per session.
    let flush = |pending: &mut Vec<Hit>, failure: &Option<String>, out: &mut LogScan| {
        for mut h in pending.drain(..) {
            h.failure = failure.clone();
            out.hits.push(h);
        }
    };

    for (i, &m) in msgs.iter().enumerate() {
        if m.starts_with("PATCH DIRECTORY") {
            // A new updater session (logs from bug reports may be concatenated).
            flush(&mut pending, &session_failure, &mut out);
            if seen_session_start {
                out.sessions += 1;
            }
            seen_session_start = true;
            executed.clear();
            swapped.clear();
            own_moved.clear();
            install_dir = None;
            staged = false;
            last_step = None;
            session_failure = None;
            continue;
        }
        if let Some(d) = m.strip_prefix("INSTALLATION DIRECTORY ") {
            install_dir = Some(d.trim());
            continue;
        }
        if let Some(d) = m.strip_prefix("WORKING DIRECTORY ") {
            if install_dir.is_some_and(|inst| !inst.eq_ignore_ascii_case(d.trim())) {
                staged = true;
                out.staged_sessions += 1;
            }
            continue;
        }
        if m.starts_with("DRAFT ") || m.starts_with("EXECUTE ") {
            last_step = Some(m);
        }
        if m.starts_with("### draft failed") || m.starts_with("### execution failed") {
            let f = format!("{} ({m})", last_step.unwrap_or("<no DRAFT/EXECUTE line before it>"));
            session_failure = Some(f.clone());
            out.failure = Some(f);
            continue;
        }
        if let Some(f) = action_file(raws[i], "EXECUTE") {
            if m.starts_with("EXECUTE REMOVEFILE ") {
                if let Some(base) = f.strip_suffix(".moz-backup") {
                    if executed.contains(base) {
                        own_moved.insert(base.to_ascii_lowercase());
                    }
                }
            }
            executed.insert(f);
            continue;
        }
        if let Some(f) = action_file(raws[i], "FINISH") {
            out.finish_lines += 1;
            if staged {
                continue;
            }
            let doesnt_exist = format!("backup_restore: backup file doesn't exist: {f}.moz-backup");
            let window: Vec<&str> = msgs[i + 1..].iter().copied().take_while(|n| !n.starts_with("FINISH ")).collect();
            if executed.contains(f) {
                // Forward-order swap (H5-run): only in a failed session, where
                // Finish restores rather than discards.
                if session_failure.is_none() || window.iter().any(|n| *n == doesnt_exist) || restore_failed(&window, f) {
                    continue;
                }
                let key = f.to_ascii_lowercase();
                if let Some(pos) = swapped.iter().position(|(b, _)| *b == key) {
                    let (_, via) = swapped.remove(pos);
                    pending.push(Hit {
                        file: win_ident(f).to_string(),
                        logged: f.to_string(),
                        line_no: i + 1,
                        finish: m.to_string(),
                        failure: None,
                        via: Some(via),
                    });
                }
                if m.starts_with("FINISH REMOVEFILE ") {
                    if let Some(base) = f.strip_suffix(".moz-backup").filter(|b| !own_moved.contains(&b.to_ascii_lowercase())) {
                        swapped.push((base.to_ascii_lowercase(), format!("line {}: {m}", i + 1)));
                    }
                }
                continue;
            }
            if window.iter().any(|n| *n == doesnt_exist) {
                continue;
            }
            let hit = Hit { file: win_ident(f).to_string(), logged: f.to_string(), line_no: i + 1, finish: m.to_string(), failure: None, via: None };
            let refused = format!("backup_restore: not restoring a backup that this run did not create: {f}.moz-backup");
            if window.iter().any(|n| *n == refused) {
                // H7-run: a B1-patched updater left the stale backup alone.
                out.refused_restores.push(hit);
                continue;
            }
            if restore_failed(&window, f) {
                // G13-run: a stale backup was there, but renaming it over FILE
                // failed (pre-fix updater, FILE a running image): not restored.
                out.failed_restores.push(hit);
            } else {
                pending.push(hit);
            }
        }
    }
    flush(&mut pending, &session_failure, &mut out);
    // firefox.exe first, then log order (stable sort).
    out.hits.sort_by_key(|h| !h.file.eq_ignore_ascii_case("firefox.exe"));
    out
}

pub fn scan_file(path: &Path) -> Result<LogScan, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(scan_text(&String::from_utf8_lossy(&bytes)))
}

/// Whether a directory walk of `--scan-logs` picks `p` (case-insensitive): a
/// name ending with `update.log` (`update.log`, `last-update.log`,
/// `iter3-update.log`, ...) or `update-elevated.log` (the elevated or
/// service updater's log as Firefox keeps it: `update-elevated.log`,
/// `last-update-elevated.log`, `backup-update-elevated.log`), or a `*.log` in a
/// directory named `UpdateLogs` (the Maintenance Service's secure output,
/// `<hash>.log`; I4, S3 VM collections).
fn is_update_log(p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|n| n.to_str()).map(|n| n.to_ascii_lowercase()) else {
        return false;
    };
    if name.ends_with("update.log") || name.ends_with("update-elevated.log") {
        return true;
    }
    name.ends_with(".log")
        && p.parent()
            .and_then(|d| d.file_name())
            .and_then(|d| d.to_str())
            .is_some_and(|d| d.eq_ignore_ascii_case("UpdateLogs"))
}

/// Expand `--scan-logs` arguments: files as given, directories searched
/// recursively for the update logs `is_update_log` accepts. Sorted per directory.
pub fn collect_logs(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, out)?;
            } else if is_update_log(&p) {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut out)?;
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            return Err(format!("--scan-logs: no such file or directory: {}", p.display()));
        }
    }
    Ok(out)
}

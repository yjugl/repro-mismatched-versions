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

/// One flagged `FINISH` line.
#[derive(Clone, Debug)]
pub struct Hit {
    /// Install-relative file, as logged.
    pub file: String,
    /// 1-based line number in the log.
    pub line_no: usize,
    /// The `FINISH` line, without its timestamp.
    pub finish: String,
    /// The session's failure phase line (see `LogScan::failure`).
    pub failure: Option<String>,
}

/// Result of scanning one update.log.
#[derive(Clone, Debug, Default)]
pub struct LogScan {
    /// Hits, `firefox.exe` first, then in log order.
    pub hits: Vec<Hit>,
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
                s.push_str(&format!("  SIGNATURE {}: line {}: {}\n", h.file, h.line_no, h.finish));
            }
        }
        s
    }
}

/// `FINISH`/`EXECUTE` action types that go through `backup_finish`.
fn action_file<'a>(msg: &'a str, verb: &str) -> Option<&'a str> {
    let rest = msg.strip_prefix(verb)?.strip_prefix(' ')?;
    let (kind, file) = rest.split_once(' ')?;
    matches!(kind, "ADD" | "PATCH" | "REMOVEFILE").then(|| file.trim())
}

/// Scan update.log text.
pub fn scan_text(text: &str) -> LogScan {
    let msgs: Vec<&str> = text.lines().map(log_msg).collect();
    let mut out = LogScan::default();
    let mut executed: HashSet<&str> = HashSet::new();
    let mut install_dir: Option<&str> = None;
    let mut staged = false;
    let mut last_step: Option<&str> = None;
    let mut session_failure: Option<String> = None;
    let mut pending: Vec<Hit> = Vec::new();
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
        if let Some(f) = action_file(m, "EXECUTE") {
            executed.insert(f);
            continue;
        }
        if let Some(f) = action_file(m, "FINISH") {
            out.finish_lines += 1;
            if staged || executed.contains(f) {
                continue;
            }
            let doesnt_exist = format!("backup_restore: backup file doesn't exist: {f}.moz-backup");
            let restored = !msgs[i + 1..]
                .iter()
                .take_while(|n| !n.starts_with("FINISH "))
                .any(|n| *n == doesnt_exist);
            if restored {
                pending.push(Hit { file: f.to_string(), line_no: i + 1, finish: m.to_string(), failure: None });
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

/// Expand `--scan-logs` arguments: files as given, directories searched
/// recursively for files whose name ends with `update.log` (case-insensitive:
/// `update.log`, `last-update.log`, `iter3-update.log`, ...). Sorted per directory.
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
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with("update.log"))
            {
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

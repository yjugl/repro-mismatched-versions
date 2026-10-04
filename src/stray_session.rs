//! SR-D2: the `--pause-at` stray's session. `--stray-exit kill-after-write`
//! keeps the stray (the updater suspended) until it has written
//! `ffprofile/sessionstore-backups/recovery.jsonlz4` after its launch, then
//! kills its tree; `--stray-exit close` (with `--stray-visible`: no
//! `--headless`) posts `WM_CLOSE` to its browser windows after that write
//! and waits for its exit (a real clean shutdown). Either way the updater is
//! resumed afterwards, by the caller (`updater::launch_during_update_inner`).
//! `StraySession` records the timings (launch -> write, write -> kill), what
//! the files hold, `latestBuildID` and the upgrade backups written, and the
//! profile's session files are copied to `<run>/session-after-stray/`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::session::{self, SEED_PATH_PREFIX};
use crate::launch_tree::{Follow, FollowRecord};
use crate::session_launch::{
    ensure_session_user_js, final_write_complete_since, final_write_done_since, processes_in, seeded_in, written_since, SessionHit,
    StartupProgress, WindowGeometry, CLOSE_AFTER_WRITE, CLOSE_REPOST, CLOSE_TIMEOUT, DRAIN_TIMEOUT, HANG_CAPTURE_AFTER, NO_WINDOW_TIMEOUT, SETTLE_TIMEOUT,
    TROUBLESHOOT_TITLE,
};
use crate::updater;

/// The longest wait for the stray's first `recovery.jsonlz4` write, from its launch.
pub const STRAY_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// `--stray-write-any` (SR5-run): act on the first `recovery.jsonlz4` write
/// after the launch whatever it holds, instead of waiting for the seed's URLs
/// (or `SETTLE_TIMEOUT`). For a carried profile whose session no longer holds
/// the seed, where the default rule kills the stray only at 20 s (after
/// `latestBuildID` was flushed).
static WRITE_ANY: AtomicBool = AtomicBool::new(false);

pub fn set_write_any(on: bool) {
    WRITE_ANY.store(on, Ordering::Relaxed);
}

fn write_any() -> bool {
    WRITE_ANY.load(Ordering::Relaxed)
}

/// How the pause stray ends once it has written its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrayEnd {
    /// Kill the tree right after the write (a crash, for session restore).
    KillAfterWrite,
    /// `WM_CLOSE` its browser windows `CLOSE_AFTER_WRITE` after the write and
    /// wait for the exit (visible stray only).
    Close,
}

impl StrayEnd {
    pub fn label(self) -> &'static str {
        match self {
            StrayEnd::KillAfterWrite => "kill-after-write",
            StrayEnd::Close => "close",
        }
    }
}

/// The pause stray's command with `--stray-visible` or an SR-D2 exit:
/// `--wait-for-browser` (visible: the launched process lives as long as the
/// browser) or `--headless`, always `--new-instance --profile <profile>` and
/// `MOZ_NO_REMOTE=1`, stdout / stderr to `console`. `SESSION_USER_JS` is
/// added to the profile's `user.js` (already there on a seeded profile).
pub fn stray_session_command(firefox: &Path, install: &Path, profile: &Path, visible: bool, console: &Path) -> Result<Command, String> {
    ensure_session_user_js(profile)?;
    *GEOMETRY_AT_SPAWN.lock().unwrap_or_else(|e| e.into_inner()) = Some(WindowGeometry::read(profile));
    let out = fs::File::create(console).map_err(|e| format!("create {}: {e}", console.display()))?;
    let err = out.try_clone().map_err(|e| format!("console handle: {e}"))?;
    let mut cmd = Command::new(firefox);
    cmd.current_dir(install)
        .arg(if visible { "--wait-for-browser" } else { "--headless" })
        .args(["--new-instance", "--profile", &profile.to_string_lossy()])
        .env("MOZ_NO_REMOTE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    Ok(cmd)
}

/// SR-O18: the `main-window` entry the stray read, taken when its command
/// is built (just before the spawn), picked up by `end_stray`.
static GEOMETRY_AT_SPAWN: std::sync::Mutex<Option<WindowGeometry>> = std::sync::Mutex::new(None);

/// The session file names of a profile (`sessionstore.jsonlz4`,
/// `sessionstore-backups/*`), taken before the stray's launch: a name absent
/// then is new (e.g. `previous.jsonlz4`, a rename that keeps the times).
pub fn session_names(profile: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if profile.join("sessionstore.jsonlz4").is_file() {
        out.insert("sessionstore.jsonlz4".to_string());
    }
    if let Ok(rd) = fs::read_dir(profile.join("sessionstore-backups")) {
        for e in rd.flatten() {
            out.insert(format!("sessionstore-backups/{}", e.file_name().to_string_lossy()));
        }
    }
    out
}

/// How the stray touched a file: written (mtime after the launch), created
/// (creation time after it: `upgrade.jsonlz4-<id>` is a copy that keeps the
/// source's mtime), new name (a rename), or older.
fn touched(path: &Path, rel: &str, before: &BTreeSet<String>, since: SystemTime) -> Option<&'static str> {
    let meta = fs::metadata(path).ok()?;
    if meta.modified().is_ok_and(|t| t >= since) {
        Some("written by the stray")
    } else if meta.created().is_ok_and(|t| t >= since) {
        Some("created by the stray (copy, mtime kept)")
    } else if !before.contains(rel) {
        Some("new since the launch (renamed, times kept)")
    } else {
        None
    }
}

/// A session file in one line: how the stray touched it, windows, tabs,
/// seeded open / closed tabs, `lastSessionState`, or why it does not decode.
fn file_line(path: &Path, rel: &str, expected: &BTreeSet<String>, before: &BTreeSet<String>, since: SystemTime) -> String {
    let Ok(meta) = fs::metadata(path) else { return "absent".to_string() };
    let written = touched(path, rel, before, since).unwrap_or("older, untouched");
    let body = fs::read(path)
        .map_err(|e| format!("read: {e}"))
        .and_then(|d| session::mozlz4_decode(&d))
        .and_then(|j| serde_json::from_slice::<serde_json::Value>(&j).map_err(|e| format!("JSON: {e}")))
        .map(|v| session::summarize(&v));
    match body {
        Ok(s) => {
            let last = s.last_session.as_ref().map_or(String::new(), |l| {
                format!(", lastSessionState {} tab(s) ({} seeded)", l.tab_count(), l.seeded().len())
            });
            let tabs: Vec<String> = s.state.windows.iter().flat_map(|w| w.tabs.iter()).cloned().collect();
            format!(
                "{written}, {} bytes: {} window(s), {} tab(s), seeded open {}/{}, seeded closed {}{last}; tabs: {}",
                meta.len(),
                s.state.windows.len(),
                s.state.tab_count(),
                s.state.seeded().intersection(expected).count(),
                expected.len(),
                s.state.closed_seeded().intersection(expected).count(),
                tabs.join(" ")
            )
        }
        Err(e) => format!("{written}, {} bytes: does not decode ({e})", meta.len()),
    }
}

/// A file's mtime in ms after `since` (`None` if absent or older).
fn mtime_ms(path: &Path, since: SystemTime) -> Option<u64> {
    let t = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    t.duration_since(since).ok().map(|d| d.as_millis() as u64)
}

/// What the pause stray did with its session. Times are ms from its launch.
pub struct StraySession {
    pub end: StrayEnd,
    pub visible: bool,
    /// Seeded paths expected in the write (`<run>/session-seed.txt`; empty unseeded).
    pub expected: BTreeSet<String>,
    /// First `recovery.jsonlz4` write after the launch: (seen at, mtime).
    pub first_write: Option<(u64, Option<u64>)>,
    /// The write acted on: (seen at, mtime, held every expected seeded URL).
    pub acted_on: Option<(u64, Option<u64>, bool)>,
    /// No write within `STRAY_WRITE_TIMEOUT`.
    pub timed_out: bool,
    /// The stray exited by itself before the harness acted: (at, code).
    pub exited_early: Option<(u64, i32)>,
    /// The harness killed the tree at (`KillAfterWrite`, a failed close, a timeout).
    pub kill_ms: Option<u64>,
    /// `recovery.jsonlz4`'s mtime when the stray ended (the kill minus it =
    /// the write-to-kill delay).
    pub last_recovery_mtime_ms: Option<u64>,
    /// `Close`: `WM_CLOSE` at, to how many windows, re-posted.
    pub close_ms: Option<u64>,
    pub closed_windows: usize,
    pub close_reposted: bool,
    pub clean_exit_failed: Option<String>,
    /// SR-O11: `Close` hung after its final write, as `session_launch`'s
    /// CLEAN-THEN-KILLED (SR-C1): killed `CLOSE_TIMEOUT` after `WM_CLOSE`
    /// with `sessionstore.jsonlz4` written after the launch and
    /// `sessionCheckpoints.json` holding `sessionstore-final-state-write-complete`
    /// (`final_write_done_since`, checked at the kill). `clean_exit_ok` accepts it.
    pub final_write_then_killed: bool,
    /// SR-O1: the hung tree's state at the kill (`hang::capture`, `<run>/hang-stray/`).
    pub hang: Option<crate::hang::HangCapture>,
    /// Exit code (`None` = killed by the harness).
    pub exit: Option<i32>,
    pub end_ms: u64,
    pub clean_written: bool,
    pub checkpoints_complete: bool,
    pub prefs_written: bool,
    /// `browser.sessionstore.upgradeBackup.latestBuildID` in `prefs.js` afterwards.
    pub latest_build_id: String,
    /// `upgrade.jsonlz4-<id>` made by the stray (written, created or new; ids).
    pub upgrades_written: Vec<String>,
    /// (file, one line) for each session file afterwards.
    pub files: Vec<(String, String)>,
    pub hits: Vec<SessionHit>,
    pub windows: Vec<String>,
    pub dialogs: Vec<String>,
    pub console: PathBuf,
    pub console_lines: usize,
    pub session_lines: usize,
    /// `firefox.exe` processes of the tree still running 10 s after the exit.
    pub drained: Vec<String>,
    /// Session files copied to `<run>/session-after-stray/`.
    pub copied: Result<usize, String>,
    /// SR-O8: how far SessionStore's startup got (STALLED: no `initSession`
    /// before the harness's `WM_CLOSE` / kill, SR-O5).
    pub startup: StartupProgress,
    /// SR-O18: the profile's `xulstore.json` `main-window` entry at the spawn.
    pub geometry: WindowGeometry,
    /// SR-O15: the stray followed across a Troubleshoot Mode restart
    /// (`launch_tree::Follow`: prediction, restart processes, the prompt
    /// closed = quit; headless: ended after the predicted restart).
    pub follow: FollowRecord,
}

impl StraySession {
    /// The kill minus the last recovery write (ms).
    pub fn write_to_kill_ms(&self) -> Option<u64> {
        Some(self.kill_ms?.saturating_sub(self.last_recovery_mtime_ms?))
    }

    /// `Close`: a clean exit as far as session restore can tell: exit 0
    /// after `WM_CLOSE`, or CLEAN-THEN-KILLED (`final_write_then_killed`).
    pub fn clean_exit_ok(&self) -> bool {
        self.end == StrayEnd::Close
            && ((self.exit == Some(0) && self.close_ms.is_some() && self.clean_exit_failed.is_none())
                || self.final_write_then_killed)
    }

    pub fn hit_count(&self) -> (usize, usize) {
        (self.expected.iter().filter(|p| self.hits.iter().any(|h| &h.path == *p)).count(), self.expected.len())
    }

    /// One line for the attempt report and the summary.
    pub fn summary(&self) -> String {
        let write = match (self.first_write, self.timed_out) {
            (Some((seen, mt)), _) => {
                format!("first recovery write +{} ms (seen +{seen} ms)", mt.map_or("?".to_string(), |m| m.to_string()))
            }
            (None, true) => format!("NO recovery write within {} s", STRAY_WRITE_TIMEOUT.as_secs()),
            (None, false) => "NO recovery write".to_string(),
        };
        let held = match self.acted_on {
            Some((_, _, true)) if !self.expected.is_empty() => format!(" holding the {} seeded URL(s)", self.expected.len()),
            Some((_, _, false)) if !self.expected.is_empty() => " WITHOUT every seeded URL".to_string(),
            _ => String::new(),
        };
        let end = match self.end {
            StrayEnd::KillAfterWrite => match (self.kill_ms, self.write_to_kill_ms()) {
                (Some(k), Some(d)) => format!("killed +{k} ms, {d} ms after the last recovery write"),
                (Some(k), None) => format!("killed +{k} ms"),
                (None, _) => "not killed".to_string(),
            },
            StrayEnd::Close => format!(
                "close: {}, sessionstore.jsonlz4 {}, checkpoints {}",
                match (self.exit, &self.clean_exit_failed) {
                    _ if self.final_write_then_killed => format!(
                        "CLEAN-THEN-KILLED (final write complete, no exit {} s after WM_CLOSE, killed; counted as clean)",
                        CLOSE_TIMEOUT.as_secs()
                    ),
                    (_, Some(f)) => format!("FAILED ({f})"),
                    // SR-O15: ended at the Troubleshoot Mode prompt (or by itself).
                    (Some(c), None) if self.close_ms.is_none() => format!("no WM_CLOSE sent, exit {c}"),
                    (Some(c), None) => format!("exit {c} {} ms after WM_CLOSE", self.end_ms.saturating_sub(self.close_ms.unwrap_or(0))),
                    (None, None) => "killed".to_string(),
                },
                if self.clean_written { "written" } else { "NOT written" },
                if self.checkpoints_complete { "complete" } else { "INCOMPLETE" }
            ),
        };
        let early = self.exited_early.map_or(String::new(), |(ms, c)| format!("; EXITED BY ITSELF +{ms} ms (code {c})"));
        let stalled = if self.startup.stalled() { "; STALLED (no initSession before the harness ended it, SR-O5)" } else { "" };
        let troubleshoot = self.follow.troubleshoot().map_or(String::new(), |t| format!("; TROUBLESHOOT ({t})"));
        let (g, o) = self.hit_count();
        // SR-O13: no hit because the restore had not finished (a flag, as STALLED).
        let slow = match self.startup.restore_unfinished() {
            Some(r) if g < o => format!("; SLOW (restore unfinished, SR-O13: {r})"),
            _ => String::new(),
        };
        format!(
            "stray session ({}, {}): {write}{held}; {end}{early}{stalled}{slow}{troubleshoot}; seed hits {g}/{o}; latestBuildID {}; upgrade backups written: {}",
            self.end.label(),
            if self.visible { "visible" } else { "headless" },
            self.latest_build_id,
            if self.upgrades_written.is_empty() { "none".to_string() } else { self.upgrades_written.join(" ") }
        )
    }

    /// The full record (`session-status.txt`, `stray-session.txt`).
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "{}", self.summary());
        let ms = |v: Option<u64>| v.map_or("-".to_string(), |m| format!("+{m} ms"));
        let acted = match self.acted_on {
            Some((seen, mt, all)) => format!(
                "the write seen {} (mtime {}), {}",
                ms(Some(seen)),
                ms(mt),
                if self.expected.is_empty() {
                    "no seed expected".to_string()
                } else if all {
                    "holding every seeded URL".to_string()
                } else if write_any() {
                    "not holding every seeded URL (--stray-write-any: the first write after the launch is accepted)"
                        .to_string()
                } else {
                    format!("not holding every seeded URL (any write accepted from {} s)", SETTLE_TIMEOUT.as_secs())
                }
            ),
            None if self.timed_out => format!("none (no write within {} s)", STRAY_WRITE_TIMEOUT.as_secs()),
            None => "none".to_string(),
        };
        let _ = writeln!(
            s,
            "  first recovery write: mtime {}, seen {}; acted on: {acted}",
            ms(self.first_write.and_then(|w| w.1)),
            ms(self.first_write.map(|w| w.0))
        );
        let _ = writeln!(s, "  recovery.jsonlz4 mtime when the stray ended: {}", ms(self.last_recovery_mtime_ms));
        if let Some(k) = self.kill_ms {
            let _ = writeln!(
                s,
                "  kill at +{k} ms; write-to-kill delay {}",
                self.write_to_kill_ms().map_or("-".to_string(), |d| format!("{d} ms"))
            );
        }
        if let Some(c) = self.close_ms {
            let _ = writeln!(
                s,
                "  WM_CLOSE at +{c} ms to {} window(s){}; close -> end {} ms",
                self.closed_windows,
                if self.close_reposted { " (re-posted)" } else { "" },
                self.end_ms.saturating_sub(c)
            );
        }
        if let Some(f) = &self.clean_exit_failed {
            let _ = writeln!(s, "  clean exit failed: {f}");
        }
        if self.final_write_then_killed {
            let _ = writeln!(
                s,
                "  CLEAN-THEN-KILLED: the final write was complete before the kill (sessionstore.jsonlz4 written, sessionCheckpoints.json has sessionstore-final-state-write-complete): accepted as a clean exit"
            );
        }
        if let Some(h) = &self.hang {
            let _ = writeln!(s, "  hang capture (SR-O1): {}", h.summary());
        }
        if self.end == StrayEnd::Close {
            let _ = writeln!(
                s,
                "  clean exit (exit 0 after WM_CLOSE, or CLEAN-THEN-KILLED): {}",
                if self.clean_exit_ok() { "yes" } else { "NO" }
            );
        }
        let _ = writeln!(
            s,
            "  ended at +{} ms: {}; sessionstore.jsonlz4 written: {}; sessionCheckpoints.json final-state-write-complete: {}",
            self.end_ms,
            self.exit.map_or("killed by the harness".to_string(), |c| format!("exit {c}")),
            if self.clean_written { "yes" } else { "no" },
            if self.checkpoints_complete { "yes" } else { "no" }
        );
        let _ = writeln!(
            s,
            "  prefs.js {} after the launch; upgradeBackup.latestBuildID = {}; upgrade backups written: {}",
            if self.prefs_written { "rewritten" } else { "NOT rewritten" },
            self.latest_build_id,
            if self.upgrades_written.is_empty() { "none".to_string() } else { self.upgrades_written.join(" ") }
        );
        let _ = writeln!(s, "  files when the stray ended:");
        for (k, l) in &self.files {
            let _ = writeln!(s, "    {k}: {l}");
        }
        let (g, o) = self.hit_count();
        let _ = writeln!(s, "  seed marker hits during the stray: {g}/{o} expected, {} request(s)", self.hits.len());
        for h in &self.hits {
            let _ = writeln!(s, "    +{} ms {} ({})", h.ms, h.path, h.owner);
        }
        let _ = writeln!(s, "  {}", self.startup.render());
        let _ = writeln!(s, "  {}", self.geometry.render());
        s.push_str(&self.follow.render());
        let _ = writeln!(s, "  windows: {}", if self.windows.is_empty() { "(none)".to_string() } else { self.windows.join("; ") });
        if !self.dialogs.is_empty() {
            let _ = writeln!(s, "  message boxes (closed): {}", self.dialogs.join("; "));
        }
        let _ = writeln!(
            s,
            "  console: {} ({} line(s), {} mentioning SessionStore/SessionFile/SessionStartup/SessionWriter)",
            self.console.display(),
            self.console_lines,
            self.session_lines
        );
        if !self.drained.is_empty() {
            let _ = writeln!(s, "  still running {} s after the exit (then killed): {}", DRAIN_TIMEOUT.as_secs(), self.drained.join(", "));
        }
        let _ = writeln!(
            s,
            "  session files copied to session-after-stray/: {}",
            match &self.copied {
                Ok(n) => format!("{n} file(s)"),
                Err(e) => format!("FAILED: {e}"),
            }
        );
        s
    }
}

/// `firefox.exe` processes whose image is under `dir` (not the updater).
fn firefox_in(dir: &Path) -> Vec<String> {
    processes_in(dir).into_iter().filter(|p| p.to_lowercase().starts_with("firefox.exe")).collect()
}

/// End the pause stray `proc` (launched at `start` / `start_sys` on
/// `profile`, from `install`) once it has written `recovery.jsonlz4`: the
/// first write holding every seeded URL of `<run>/session-seed.txt`, or,
/// from `SETTLE_TIMEOUT`, any write after the launch (`STRAY_WRITE_TIMEOUT`
/// at most, then it is ended anyway). `KillAfterWrite` kills the tree at
/// once; `Close` posts `WM_CLOSE` to its browser windows `CLOSE_AFTER_WRITE`
/// later (SR-B2: a close during startup hung) and waits `CLOSE_TIMEOUT`
/// (re-post at `CLOSE_REPOST`, then kill). Message boxes are recorded and
/// closed. The profile's session files then go to `<run>/session-after-stray/`.
/// SR-O15: `follow` (made at the stray's spawn) follows a Troubleshoot Mode
/// restart: the prompt is closed (= quit) and the stray ends with it; a
/// headless predicted restart is killed `HEADLESS_PROMPT_GRACE` after it.
#[allow(clippy::too_many_arguments)]
pub fn end_stray(
    proc: &mut std::process::Child,
    mut follow: Follow,
    install: &Path,
    profile: &Path,
    end: StrayEnd,
    visible: bool,
    start: Instant,
    start_sys: SystemTime,
    console: &Path,
    before: &BTreeSet<String>,
) -> StraySession {
    let run_dir = profile.parent().unwrap_or(profile);
    let expected = session::read_seed_file(&run_dir.join("session-seed.txt")).unwrap_or_default();
    let recovery = profile.join("sessionstore-backups").join("recovery.jsonlz4");
    let clean = profile.join("sessionstore.jsonlz4");
    let pid = proc.id();
    let ms = |t: Instant| t.saturating_duration_since(start).as_millis() as u64;

    let mut first_write: Option<(u64, Option<u64>)> = None;
    let mut acted_on: Option<(u64, Option<u64>, bool)> = None;
    let mut last_checked: Option<SystemTime> = None;
    let mut timed_out = false;
    let mut exited_early: Option<(u64, i32)> = None;
    let mut kill_ms: Option<u64> = None;
    let mut close_at: Option<Instant> = None;
    let mut closed_windows = 0usize;
    let mut close_reposted = false;
    let mut clean_exit_failed: Option<String> = None;
    let mut final_write_then_killed = false;
    let mut hang: Option<crate::hang::HangCapture> = None;
    let mut windows: Vec<String> = Vec::new();
    let mut dialogs: Vec<String> = Vec::new();
    let mut last_recovery_mtime_ms: Option<u64> = None;
    let code: Option<i32> = loop {
        // SR-O15: the stray's tree and any restart process's (the prompt is
        // recorded and closed by `follow`).
        let pids = follow.poll();
        let now = Instant::now();
        let elapsed = now.duration_since(start);
        if !follow.root_has_exited() {
            if let Ok(Some(status)) = proc.try_wait() {
                follow.root_exited(Some(status.code().unwrap_or(-1)));
            }
        }
        if follow.done() {
            let c = follow.exit_code().unwrap_or(-1);
            if close_at.is_none() && !follow.prompt_seen() {
                exited_early = Some((ms(now), c));
            }
            break Some(c);
        }
        // Headless: the predicted restart's prompt is invisible and waits.
        let headless_prompt = follow.headless_prompt_wait();
        if headless_prompt {
            follow.end_headless_prompt();
        }
        if let Some((hwnd, t)) = updater::find_dialog_in(pids.clone()) {
            if !dialogs.contains(&t) {
                dialogs.push(t);
            }
            updater::close_dialog(hwnd);
        }
        let moz = if visible { updater::find_moz_windows_in(pids.clone()) } else { Vec::new() };
        for (_, class, title) in &moz {
            let w = format!("{class}: {title}");
            if !title.trim().is_empty() && !windows.contains(&w) {
                windows.push(w);
            }
        }
        if acted_on.is_none() {
            let mtime = fs::metadata(&recovery).and_then(|m| m.modified()).ok().filter(|t| *t >= start_sys);
            if let Some(t) = mtime {
                if first_write.is_none() {
                    first_write = Some((ms(now), mtime_ms(&recovery, start_sys)));
                }
                // Decode only a new write.
                let all = last_checked != Some(t) && {
                    last_checked = Some(t);
                    expected.is_empty() || seeded_in(&recovery).is_some_and(|s| expected.is_subset(&s))
                };
                if all || write_any() || elapsed >= SETTLE_TIMEOUT {
                    acted_on = Some((ms(now), mtime_ms(&recovery, start_sys), all));
                }
            } else if elapsed >= STRAY_WRITE_TIMEOUT {
                timed_out = true;
            }
        }
        let mut kill = headless_prompt;
        match end {
            StrayEnd::KillAfterWrite => kill |= acted_on.is_some() || timed_out,
            StrayEnd::Close => {
                let browser: Vec<usize> = moz
                    .iter()
                    .filter(|(_, class, title)| class == "MozillaWindowClass" && !title.contains(TROUBLESHOOT_TITLE))
                    .map(|(h, _, _)| *h)
                    .collect();
                let ready = timed_out
                    || acted_on.is_some_and(|(seen, _, _)| ms(now) >= seen + CLOSE_AFTER_WRITE.as_millis() as u64);
                match close_at {
                    None if ready && !browser.is_empty() => {
                        for h in &browser {
                            updater::close_dialog(*h);
                        }
                        closed_windows = browser.len();
                        close_at = Some(now);
                    }
                    None if ready && elapsed >= STRAY_WRITE_TIMEOUT + NO_WINDOW_TIMEOUT => {
                        clean_exit_failed = Some("no browser window to close".to_string());
                        kill = true;
                    }
                    None => {}
                    Some(at) => {
                        let since = now.duration_since(at);
                        if since >= HANG_CAPTURE_AFTER && hang.is_none() {
                            // SR-O1: the slow tree's state (as session_launch).
                            hang = Some(crate::hang::capture("stray", &pids, profile, console, &run_dir.join("hang-stray"), ms(now), since));
                        }
                        if since >= CLOSE_TIMEOUT {
                            clean_exit_failed = Some(format!("no exit {} s after WM_CLOSE (killed)", CLOSE_TIMEOUT.as_secs()));
                            // The CLEAN-THEN-KILLED rule at the kill (as session_launch).
                            final_write_then_killed = final_write_done_since(profile, start_sys);
                            kill = true;
                        } else if since >= CLOSE_REPOST && !close_reposted && !browser.is_empty() {
                            for h in &browser {
                                updater::close_dialog(*h);
                            }
                            close_reposted = true;
                        }
                    }
                }
            }
        }
        if kill {
            last_recovery_mtime_ms = mtime_ms(&recovery, start_sys);
            kill_ms = Some(ms(Instant::now()));
            updater::kill_tree(pid);
            follow.kill();
            let _ = proc.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let end_ms = ms(Instant::now());
    if last_recovery_mtime_ms.is_none() {
        last_recovery_mtime_ms = mtime_ms(&recovery, start_sys);
    }
    // An exit by itself: let its content processes go first.
    let mut drained = Vec::new();
    if code.is_some() {
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        loop {
            drained = firefox_in(install);
            if drained.is_empty() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
    let hits = updater::marker_hits(SEED_PATH_PREFIX, start)
        .into_iter()
        .map(|h| SessionHit { ms: ms(h.at), path: h.path, owner: h.owner })
        .collect();
    let prefs = session::PrefsFile::read(&profile.join("prefs.js"));
    let mut upgrades_written = Vec::new();
    let mut files = vec![
        ("sessionstore.jsonlz4".to_string(), file_line(&clean, "sessionstore.jsonlz4", &expected, before, start_sys)),
        (
            "sessionstore-backups/recovery.jsonlz4".to_string(),
            file_line(&recovery, "sessionstore-backups/recovery.jsonlz4", &expected, before, start_sys),
        ),
    ];
    if let Ok(rd) = fs::read_dir(profile.join("sessionstore-backups")) {
        let mut names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        for n in names.into_iter().filter(|n| n != "recovery.jsonlz4") {
            let p = profile.join("sessionstore-backups").join(&n);
            let rel = format!("sessionstore-backups/{n}");
            if let Some(id) = n.strip_prefix("upgrade.jsonlz4-") {
                if touched(&p, &rel, before, start_sys).is_some() {
                    upgrades_written.push(id.to_string());
                }
            }
            let line = file_line(&p, &rel, &expected, before, start_sys);
            files.push((rel, line));
        }
    }
    let text = fs::read(console).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let copied = crate::session_seq::copy_session_files(profile, &run_dir.join("session-after-stray")).map(|v| v.len());
    let acted = match (close_at, kill_ms) {
        (Some(at), _) => Some((ms(at), "WM_CLOSE")),
        (None, Some(k)) => Some((k, "kill")),
        (None, None) => None,
    };
    let mut startup = StartupProgress::of_launch(&text, profile, start_sys, visible, &windows, acted);
    // A message box (lockout, platform version) ends the start before the check.
    let follow = follow.finish(!dialogs.is_empty());
    // SR-O7: a headless Troubleshoot Mode restart waits in its invisible
    // prompt: no browser window, so not a stall.
    if !visible && follow.restarted && follow.crash_tracking.predict().restart {
        startup.browser_window = false;
    }
    StraySession {
        end,
        visible,
        expected,
        first_write,
        acted_on,
        timed_out,
        exited_early,
        kill_ms,
        last_recovery_mtime_ms,
        close_ms: close_at.map(ms),
        closed_windows,
        close_reposted,
        clean_exit_failed,
        final_write_then_killed,
        hang,
        exit: code,
        end_ms,
        clean_written: written_since(&clean, start_sys),
        checkpoints_complete: final_write_complete_since(profile, start_sys),
        prefs_written: written_since(&profile.join("prefs.js"), start_sys),
        latest_build_id: prefs.raw("browser.sessionstore.upgradeBackup.latestBuildID").unwrap_or("(unset)").to_string(),
        upgrades_written,
        files,
        hits,
        windows,
        dialogs,
        console: console.to_path_buf(),
        console_lines: text.lines().filter(|l| !l.trim().is_empty()).count(),
        session_lines: text
            .lines()
            .filter(|l| ["SessionStore", "SessionFile", "SessionStartup", "SessionWriter"].iter().any(|k| l.contains(k)))
            .count(),
        drained,
        copied,
        startup,
        geometry: GEOMETRY_AT_SPAWN.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default(),
        follow,
    }
}

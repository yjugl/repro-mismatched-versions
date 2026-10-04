//! SR-B2: a Firefox launch for session-restore tests. `session_launch`
//! starts `install\firefox.exe` on a profile (built like
//! `updater::relaunch_on_profile_ui`: `--new-instance --profile`,
//! `MOZ_NO_REMOTE=1`, message boxes closed, the tree killed and its startup
//! registrations removed afterwards) with session-marker URLs on the command
//! line (one tab each), waits until it has settled (every expected marker
//! request arrived, or 20 s), and ends it:
//! - `Clean`: `WM_CLOSE` to each visible `MozillaWindowClass` window (the
//!   last-window close = quit, a real clean shutdown), wait 45 s for the exit (SR-O1);
//! - `KillAfterWrite`: wait until `sessionstore-backups/recovery.jsonlz4` was
//!   written after the start (holding the URLs), then kill the tree (a crash,
//!   as far as session restore can tell: no `final-state-write-complete`);
//! - `Wait(d)`: kill after `d` (a tree that never settles).
//!
//! Session markers are the harness's loopback listener (`updater::marker`),
//! path `/bug1681745-repro/session/<run>/<i>`, page title `seed <i>`;
//! `--marker-port` fixes its port. The test-speed prefs (`SESSION_USER_JS`)
//! go to `user.js`, never the prefs under test.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::launch_tree::{CrashTracking, LaunchTree};
use crate::session::{self, seed_path, ExpectedSeed, ProfileSessions, SEED_PATH_PREFIX};
use crate::uia::{self, Click, ClickSpec};
use crate::updater;

/// "Settled" = every expected marker hit arrived, or this long.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(20);
/// `Clean`: close this long after the first recovery write (a window closed
/// during startup, before that write, hung in shutdown in the first SR-B2
/// run: `profile-before-change` reached, no exit in 30 s).
pub(crate) const CLOSE_AFTER_WRITE: Duration = Duration::from_secs(2);
/// `Clean`: wait for the exit after `WM_CLOSE`, then kill. SR-O1
/// (2026-10-04): 45 s, was 30 s; the natural "hangs" end by themselves with
/// exit 0 about 30 s after `WM_CLOSE`, so a 30 s kill landed on their exit.
pub(crate) const CLOSE_TIMEOUT: Duration = Duration::from_secs(45);
/// SR-O1: `hang::capture` of a `Clean` launch still running this long after
/// `WM_CLOSE` (normal exits take < 10 s); the kill stays at `CLOSE_TIMEOUT`.
pub(crate) const HANG_CAPTURE_AFTER: Duration = Duration::from_secs(15);
/// `Clean`: re-post `WM_CLOSE` if a window is still there after this.
pub(crate) const CLOSE_REPOST: Duration = Duration::from_secs(10);
/// `Clean`: no browser window this long after settling: give up (kill).
pub(crate) const NO_WINDOW_TIMEOUT: Duration = Duration::from_secs(10);
/// `KillAfterWrite`: longest wait for the recovery write.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// After the exit: wait for the tree's other processes (content processes) to go.
pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// First line of `SESSION_USER_JS` (also the marker that it is present).
const SESSION_USER_JS_HEAD: &str = "// SR-B2 session-test prefs (bug1681745-repro).";

/// Test-speed and test-hygiene prefs appended to `user.js` for session
/// launches (SR-B2 step 3). Never the prefs under test (`browser.startup.page`,
/// `resume_session_once`, `resume_from_crash`, `upgradeBackup.*`).
/// - Write every 2 s, also after 180 s without user input (`interval.idle`
///   is 1 h by default, SR-A1).
/// - Restore every tab at once (each one then requests its marker URL).
/// - No close / quit prompts (a `WM_CLOSE` on a 3-tab window must quit).
/// - Chrome console and `dump()` on stdout, with the SessionStore logger's
///   debug lines on the dump appender (`SessionLogger.sys.mjs:23-24`).
/// - First-run pages off: about:welcome (the `startup.homepage_welcome_url`
///   of a new profile), the privacy notice tab (`datareporting.policy.
///   firstRunURL`) and the Terms of Use modal (`termsofuse.bypassNotification`,
///   false in official builds). The upgrade "What's new" page
///   (`startup.homepage_override_url`) is left alone: realistic, and it only
///   adds an unseeded tab.
pub const SESSION_USER_JS: &str = "// SR-B2 session-test prefs (bug1681745-repro).\r\n\
user_pref(\"browser.sessionstore.interval\", 2000);\r\n\
user_pref(\"browser.sessionstore.interval.idle\", 2000);\r\n\
user_pref(\"browser.sessionstore.restore_on_demand\", false);\r\n\
user_pref(\"browser.tabs.warnOnClose\", false);\r\n\
user_pref(\"browser.warnOnQuit\", false);\r\n\
user_pref(\"browser.warnOnQuitShortcut\", false);\r\n\
user_pref(\"devtools.console.stdout.chrome\", true);\r\n\
user_pref(\"browser.dom.window.dump.enabled\", true);\r\n\
user_pref(\"browser.sessionstore.loglevel\", \"Debug\");\r\n\
user_pref(\"browser.sessionstore.log.appender.dump\", \"Debug\");\r\n\
user_pref(\"browser.aboutwelcome.enabled\", false);\r\n\
user_pref(\"startup.homepage_welcome_url\", \"\");\r\n\
user_pref(\"startup.homepage_welcome_url.additional\", \"\");\r\n\
user_pref(\"datareporting.policy.firstRunURL\", \"\");\r\n\
user_pref(\"termsofuse.bypassNotification\", true);\r\n";

/// Append `SESSION_USER_JS` to `profile/user.js` unless it is there already,
/// then SR-O21's Glean pref (`updater::ensure_glean_pref`, also on a profile
/// whose `SESSION_USER_JS` predates it).
pub fn ensure_session_user_js(profile: &Path) -> Result<(), String> {
    let path = profile.join("user.js");
    let mut js = fs::read_to_string(&path).unwrap_or_default();
    if !js.contains(SESSION_USER_JS_HEAD) {
        if !js.is_empty() && !js.ends_with('\n') {
            js.push_str("\r\n");
        }
        js.push_str(SESSION_USER_JS);
        fs::write(&path, js).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    updater::ensure_glean_pref(profile)
}

/// The pref names `SESSION_USER_JS` sets.
pub fn session_user_js_prefs() -> Vec<&'static str> {
    SESSION_USER_JS
        .lines()
        .filter_map(|l| l.strip_prefix("user_pref(\""))
        .filter_map(|l| l.split('"').next())
        .collect()
}

/// A fresh harness profile (`updater::new_harness_profile`) with the session prefs.
pub fn new_session_profile(profile: &Path) -> Result<(), String> {
    updater::new_harness_profile(profile)?;
    ensure_session_user_js(profile)
}

/// `n` session-marker URLs for `run`: `http://127.0.0.1:<port>/bug1681745-repro/session/<run>/<i>`.
pub fn session_urls(run: &str, n: usize) -> Result<Vec<String>, String> {
    let port = updater::marker_port()?;
    Ok((1..=n).map(|i| format!("http://127.0.0.1:{port}{SEED_PATH_PREFIX}{run}/{i}")).collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionExit {
    Clean,
    KillAfterWrite,
    Wait(Duration),
    /// SR-O17 `close<secs>`: kept open, then `WM_CLOSE` `secs` after the
    /// launch's start (once settled), then as `Clean` (45 s exit wait,
    /// CLEAN-THEN-KILLED): a user who keeps the window open and closes it.
    CloseAfter(Duration),
}

impl SessionExit {
    /// `clean`, `kill` (KillAfterWrite), `wait<secs>` or `close<secs>`.
    pub fn parse(s: &str) -> Result<SessionExit, String> {
        let secs = |p: &str| s.strip_prefix(p).map(str::parse::<u64>).and_then(Result::ok).map(Duration::from_secs);
        match s {
            "clean" => Ok(SessionExit::Clean),
            "kill" => Ok(SessionExit::KillAfterWrite),
            _ => match (secs("wait"), secs("close")) {
                (Some(d), _) => Ok(SessionExit::Wait(d)),
                (_, Some(d)) => Ok(SessionExit::CloseAfter(d)),
                _ => Err(format!("unknown session exit '{s}' (clean, kill, wait<secs>, close<secs>)")),
            },
        }
    }

    pub fn label(&self) -> String {
        match self {
            SessionExit::Clean => "clean".to_string(),
            SessionExit::KillAfterWrite => "kill".to_string(),
            SessionExit::Wait(d) => format!("wait{}", d.as_secs()),
            SessionExit::CloseAfter(d) => format!("close{}", d.as_secs()),
        }
    }

    /// Ended by `WM_CLOSE` (needs a window): `Clean` or `CloseAfter`.
    pub fn is_clean(&self) -> bool {
        matches!(self, SessionExit::Clean | SessionExit::CloseAfter(_))
    }
}

/// One session-marker request during the launch.
pub struct SessionHit {
    /// Milliseconds from the launch.
    pub ms: u64,
    pub path: String,
    pub owner: String,
}

/// What a session launch did.
pub struct SessionLaunch {
    pub label: String,
    pub exit_mode: SessionExit,
    pub visible: bool,
    /// URLs on the command line (one tab each).
    pub urls: Vec<String>,
    /// URLs whose marker hits are expected (the command-line ones, or a
    /// seed's for a launch that should restore it, SR-B3).
    pub expected: Vec<String>,
    /// Exit code of the launched process; `None` if the harness killed it.
    pub exit: Option<i32>,
    /// The harness killed the tree (`KillAfterWrite`, `Wait`, or a failed clean exit).
    pub killed: bool,
    /// Every expected hit arrived at (ms); `None` = settled by the 20 s timeout.
    pub settled_ms: Option<u64>,
    pub hits: Vec<SessionHit>,
    /// `Clean`: `WM_CLOSE` posted at (ms), to how many windows, re-posted.
    pub close_ms: Option<u64>,
    pub closed_windows: usize,
    pub close_reposted: bool,
    /// The launched process exited (or was killed) at (ms).
    pub end_ms: u64,
    /// `Clean`: the process did not exit by itself (killed) or no window was found.
    pub clean_exit_failed: Option<String>,
    /// SR-C1: `Clean` hung after its final write: when the harness killed it
    /// (`CLOSE_TIMEOUT` after `WM_CLOSE`), `sessionstore.jsonlz4` had been
    /// written after the launch and `sessionCheckpoints.json` (rewritten by
    /// this launch) held `sessionstore-final-state-write-complete`. For
    /// session restore that is a clean exit (SR0-run saw 3 of 24 visible
    /// clean exits hang like this); `clean_exit_ok` accepts it.
    pub final_write_then_killed: bool,
    /// SR-O1: what the tree was doing when it was killed `CLOSE_TIMEOUT`
    /// after `WM_CLOSE` (`hang::capture`, `<console dir>/hang-<label>/`).
    pub hang: Option<crate::hang::HangCapture>,
    /// `sessionstore.jsonlz4` written after the launch.
    pub clean_written: bool,
    /// `recovery.jsonlz4` written after the launch (holding the URLs) at (ms),
    /// first seen by the poll (every 100 ms).
    pub recovery_ms: Option<u64>,
    /// `recovery.jsonlz4` written after the launch, with or without the URLs,
    /// first seen at (ms).
    pub recovery_any_ms: Option<u64>,
    pub recovery_written: bool,
    /// SR-B3: the visible downgrade window (`profileDowngrade.xhtml`, "You've
    /// launched an older version"), closed by the harness (WM_CLOSE = quit).
    pub downgrade_window: Option<String>,
    /// SR-F1 `+click=<name>`: the button clicked through UI Automation, in
    /// the downgrade window (instead of `WM_CLOSE`) or in `about:sessionrestore`.
    pub click: Option<Click>,
    /// SR-F1: a click was requested (the name), whether or not a window for it came.
    pub click_requested: Option<String>,
    /// SR-O16: the second click of `+click=Open+click=<button>` (in the
    /// `about:sessionrestore` window of the Troubleshoot Mode browser).
    pub then_click: Option<Click>,
    pub then_click_requested: Option<String>,
    /// Visible Gecko top-level windows seen (`class: title`).
    pub windows: Vec<String>,
    /// Message boxes seen (then closed).
    pub dialogs: Vec<String>,
    pub crashreporter: bool,
    /// SR-O23: `crashreporter.exe` helpers (`--ping-cleanup`, ...) the
    /// teardown killed, not counted as a crash.
    pub crash_helpers: Vec<String>,
    pub console: PathBuf,
    pub console_lines: usize,
    /// Console lines mentioning SessionStore / SessionFile / SessionStartup / SessionWriter.
    pub session_lines: usize,
    /// Processes still running from the install dir after the cleanup.
    pub leftover: Vec<String>,
    /// Processes that were still running from the install dir after the
    /// launched process's exit (before the harness cleanup).
    pub drained: Vec<String>,
    /// SR2-run `--drop-window-geometry`: the `main-window` entry removed from
    /// the profile's `xulstore.json` before the launch (its JSON), if any.
    pub dropped_geometry: Option<String>,
    /// SR-O18: the `main-window` entry the launch read (after any drop).
    pub geometry: WindowGeometry,
    /// SR-O9: whether the startup cache was purged (`CachePurge`).
    pub cache: CachePurge,
    /// SR-O8: how far SessionStore's startup got (`StartupProgress`; STALLED).
    pub startup: StartupProgress,
    /// SR-O13: the host's CPU load during the launch.
    pub host: HostLoad,
    /// SR-O7: `prefs.js` / `parent.lock` before the launch (the restart prediction).
    pub crash_tracking: CrashTracking,
    /// SR-O7: the launch restarted (`launch_tree::LaunchTree`): a `firefox.exe`
    /// of the install outside the launched process's tree was followed, and
    /// `exit` is the last restart process's (the launched process's own exit
    /// is in `restart_render`).
    pub restarted: bool,
    /// SR-O7: `LaunchTree::render` (empty without a restart).
    pub restart_render: String,
    /// SR-O7: the Troubleshoot Mode prompt (`safeMode.xhtml`), if one came.
    pub troubleshoot_prompt: Option<TroubleshootPrompt>,
}

/// SR-O7: Firefox's "Open Firefox in Troubleshoot Mode?" prompt
/// (`safeMode.xhtml`, opened by `BrowserGlue._beforeUIStartup` in safe mode,
/// before any browser window): automatic after too many startup crashes (a
/// restart, text "closed unexpectedly while starting"), or requested (Shift
/// held at the start). The harness closes it (`WM_CLOSE` = its
/// `dialogcancel` = `quit(eForceQuit)`), unless `+click=Open` continues into
/// Troubleshoot Mode.
#[derive(Clone, Debug)]
pub struct TroubleshootPrompt {
    /// `class: title`.
    pub window: String,
    /// Its accessible names (UI Automation), or the error.
    pub text: Result<String, String>,
    /// First seen, ms from the launch.
    pub seen_ms: u64,
    /// Owned by a restart process (not the launched tree).
    pub in_restart: bool,
    /// `WM_CLOSE` posted (and re-posted) by the harness: how many times.
    pub closes: usize,
    /// `+click=Open` clicked it (continued into Troubleshoot Mode).
    pub continued: bool,
}

/// The prompt's text after startup crashes (`auto-safe-mode-description`).
pub const AUTO_SAFE_MODE_TEXT: &str = "closed unexpectedly while starting";

impl TroubleshootPrompt {
    /// Automatic (startup crashes) vs requested: from its text, else from the restart.
    pub fn automatic(&self) -> bool {
        match &self.text {
            Ok(t) => t.contains(AUTO_SAFE_MODE_TEXT),
            Err(_) => self.in_restart,
        }
    }

    pub fn render(&self) -> String {
        let kind = if self.automatic() {
            "AUTOMATIC (too many startup crashes)"
        } else {
            "requested (no startup-crash text: Shift held, or -safe-mode)"
        };
        let owner = if self.in_restart { "in the restart process" } else { "in the launched tree" };
        let action = if self.continued {
            "continued into Troubleshoot Mode ('Open' clicked)".to_string()
        } else if self.closes > 0 {
            format!("closed by the harness (WM_CLOSE = its cancel = quit; posted {}x)", self.closes)
        } else {
            "left open".to_string()
        };
        let text = match &self.text {
            Ok(t) => t.clone(),
            Err(e) => format!("(text not read: {e})"),
        };
        format!("Troubleshoot Mode prompt (SR-O7) at {} ms, {kind}, {owner}: {}; {action}; text: {text}", self.seen_ms, self.window)
    }
}

impl SessionLaunch {
    pub fn render(&self) -> String {
        let mut s = String::new();
        let exit = match self.exit {
            Some(c) => format!("exit {c}"),
            None if self.killed => "killed by the harness".to_string(),
            None => "exit code unknown".to_string(),
        };
        let _ = writeln!(
            s,
            "session launch [{}] ({}, exit mode {}): {exit}, ended at {} ms",
            self.label,
            if self.visible { "visible" } else { "headless" },
            self.exit_mode.label(),
            self.end_ms
        );
        if self.urls != self.expected {
            let _ = writeln!(s, "  URLs on the command line: {}; expected hits: the seed's {}", self.urls.len(), self.expected.len());
        }
        let expected: BTreeSet<String> = self.expected.iter().filter_map(|u| seed_path(u)).collect();
        let got: BTreeSet<&str> = self.hits.iter().map(|h| h.path.as_str()).filter(|p| expected.contains(*p)).collect();
        let _ = writeln!(
            s,
            "  settled: {}",
            match self.settled_ms {
                Some(ms) => format!("{ms} ms (every expected marker hit arrived)"),
                None => format!("by the {} s timeout", SETTLE_TIMEOUT.as_secs()),
            }
        );
        let _ = writeln!(s, "  marker hits: {}/{} expected URL(s), {} request(s)", got.len(), expected.len(), self.hits.len());
        for h in &self.hits {
            let _ = writeln!(s, "    +{} ms {} ({})", h.ms, h.path, h.owner);
        }
        if let Some(ms) = self.close_ms {
            let _ = writeln!(
                s,
                "  WM_CLOSE at {ms} ms to {} window(s){}; close -> exit {} ms",
                self.closed_windows,
                if self.close_reposted { " (re-posted)" } else { "" },
                self.end_ms.saturating_sub(ms)
            );
        }
        if let Some(f) = &self.clean_exit_failed {
            let _ = writeln!(s, "  clean exit failed: {f}");
        }
        if self.final_write_then_killed {
            let _ = writeln!(
                s,
                "  CLEAN-THEN-KILLED: the final write was complete before the kill (sessionstore.jsonlz4 written, \
sessionCheckpoints.json has sessionstore-final-state-write-complete): accepted as a clean exit"
            );
        }
        if let Some(h) = &self.hang {
            let _ = writeln!(s, "  hang capture (SR-O1): {}", h.summary());
        }
        let _ = writeln!(
            s,
            "  sessionstore.jsonlz4 written after the launch: {}",
            if self.clean_written { "yes" } else { "no" }
        );
        let _ = writeln!(
            s,
            "  recovery.jsonlz4 written after the launch: {}",
            match (self.recovery_written, self.recovery_ms, self.recovery_any_ms) {
                (_, Some(ms), _) if !self.expected.is_empty() => format!("yes, with the URLs, first seen at {ms} ms"),
                (_, Some(ms), _) => format!("yes, first seen at {ms} ms"),
                (_, None, Some(ms)) => format!("yes, WITHOUT every expected URL, first seen at {ms} ms"),
                (true, None, None) => "yes".to_string(),
                (false, _, _) => "no".to_string(),
            }
        );
        if let Some(w) = &self.downgrade_window {
            let how = match &self.click {
                Some(c) if c.ok() && !c.fallback_close => "a button clicked",
                Some(_) => "click failed, closed = quit",
                None => "closed = quit",
            };
            let _ = writeln!(s, "  downgrade window ({how}): {w}");
        }
        match (&self.click, &self.click_requested) {
            (Some(c), _) => {
                let _ = write!(s, "  {}", c.render());
            }
            (None, Some(name)) => {
                let _ = writeln!(
                    s,
                    "  click '{name}' requested: no downgrade window and no '{}' browser window seen, nothing clicked",
                    uia::SESSIONRESTORE_TITLE
                );
            }
            (None, None) => {}
        }
        match (&self.then_click, &self.then_click_requested) {
            (Some(c), _) => {
                let _ = write!(s, "  then (SR-O16): {}", c.render());
            }
            (None, Some(name)) => {
                let _ = writeln!(
                    s,
                    "  then click '{name}' requested (SR-O16): no '{}' browser window after a working 'Open', nothing clicked",
                    uia::SESSIONRESTORE_TITLE
                );
            }
            (None, None) => {}
        }
        let _ = writeln!(s, "  {}", self.cache.render());
        let _ = writeln!(s, "  {}", self.startup.render());
        let (got, of) = self.hit_count();
        let _ = writeln!(s, "  {}", self.startup.restore_render(of > 0 && got == of));
        let _ = writeln!(s, "  {}", self.host.render(self.startup.acted_ms));
        let predicted = self.crash_tracking.predict().restart;
        let _ = writeln!(
            s,
            "  {}; observed: {}{}",
            self.crash_tracking.render(),
            if self.restarted { "a restart" } else { "no restart" },
            if predicted != self.restarted { " (MISMATCH)" } else { "" }
        );
        s.push_str(&self.restart_render);
        if let Some(t) = &self.troubleshoot_prompt {
            let _ = writeln!(s, "  {}", t.render());
        }
        if let Some(g) = &self.dropped_geometry {
            let _ = writeln!(s, "  xulstore.json main-window removed before the launch (--drop-window-geometry): {g}");
        }
        let _ = writeln!(s, "  {}", self.geometry.render());
        let _ = writeln!(s, "  windows: {}", if self.windows.is_empty() { "(none)".to_string() } else { self.windows.join("; ") });
        if !self.dialogs.is_empty() {
            let _ = writeln!(s, "  message boxes (closed): {}", self.dialogs.join("; "));
        }
        if self.crashreporter {
            let _ = writeln!(s, "  crashreporter.exe seen");
        }
        if !self.crash_helpers.is_empty() {
            let _ = writeln!(s, "  crashreporter.exe helper(s) killed by the teardown, not a crash (SR-O23): {}", self.crash_helpers.join("; "));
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
            "  processes left from the tree after the cleanup: {}",
            if self.leftover.is_empty() { "none".to_string() } else { self.leftover.join(", ") }
        );
        s
    }

    /// A clean exit as far as session restore can tell: exit 0 after
    /// `WM_CLOSE`, or killed after a complete final write (`final_write_then_killed`).
    pub fn clean_exit_ok(&self) -> bool {
        (self.exit == Some(0) && self.clean_exit_failed.is_none()) || self.final_write_then_killed
    }

    /// How the launch ended: `exit N`, `clean` (exit 0 after WM_CLOSE),
    /// `clean-then-killed`, `killed`.
    pub fn end_label(&self) -> String {
        match self.exit {
            _ if self.final_write_then_killed => "clean-then-killed".to_string(),
            Some(0) if self.close_ms.is_some() && self.clean_exit_failed.is_none() => "clean".to_string(),
            Some(c) => format!("exit {c}"),
            None if self.killed => "killed".to_string(),
            None => "unknown".to_string(),
        }
    }

    /// The expected seeded paths all hit.
    pub fn all_hit(&self) -> bool {
        let (got, of) = self.hit_count();
        got == of
    }

    /// (expected seeded paths hit, expected seeded paths).
    pub fn hit_count(&self) -> (usize, usize) {
        let expected: BTreeSet<String> = self.expected.iter().filter_map(|u| seed_path(u)).collect();
        (expected.iter().filter(|p| self.hits.iter().any(|h| &h.path == *p)).count(), expected.len())
    }

    /// SR-O8: the launch stalled before SessionStore's initialization (SR-O5).
    pub fn stalled(&self) -> bool {
        self.startup.stalled()
    }

    /// SR-O13 `SLOW`: not every expected hit, and either (a) SessionStore's
    /// restore had not had the time to load its tabs when the harness ended
    /// the launch (`StartupProgress::restore_unfinished`, whatever the host
    /// load), or (b) the restore finished with at least as many tabs as
    /// expected URLs (not thrown) but the host was starved (`HostLoad` mean
    /// >= `STARVED_BUSY_PCT` up to the harness's action: the tabs' content
    /// processes too slow to request their pages in time, `sr-o13-load`'s
    /// DEGRADED steps). The reason and the host's CPU load.
    pub fn slow(&self) -> Option<String> {
        let (got, of) = self.hit_count();
        if of == 0 || got == of {
            return None;
        }
        let p = &self.startup;
        let host = self.host.short(p.acted_ms);
        if let Some(why) = p.restore_unfinished() {
            return Some(format!("{why}; {host}"));
        }
        let (mean, _) = self.host.stats(p.acted_ms)?;
        let created = p.tabs_created.filter(|c| c.1)?.0;
        if !p.initialized() || p.will_restore != Some(true) || p.restore_tabs < of || mean < STARVED_BUSY_PCT {
            return None;
        }
        Some(format!(
            "the restore of {} tab(s) created them at {created} ms, but only {got}/{of} seeded tab(s) requested their page before the {} at {} ms; {host}",
            p.restore_tabs,
            p.acted_how,
            p.acted_ms.unwrap_or(0)
        ))
    }

    /// SR-O7 `TROUBLESHOOT`: the launch ended at the Troubleshoot Mode prompt
    /// (not continued past it), or (headless: no window list) restarted when
    /// the startup-crash tracking predicted the automatic restart. The detail.
    pub fn troubleshoot(&self) -> Option<String> {
        let crashes = self.crash_tracking.predict().recent_after;
        match &self.troubleshoot_prompt {
            Some(t) if !t.continued => Some(if t.automatic() {
                format!(
                    "automatic Troubleshoot Mode{}, recent_crashes {crashes}; prompt {}",
                    if self.restarted { " restart" } else { "" },
                    if t.closes > 0 { "closed = quit" } else { "not closed" }
                )
            } else {
                format!("requested Troubleshoot Mode prompt; {}", if t.closes > 0 { "closed = quit" } else { "not closed" })
            }),
            Some(_) => None,
            None if !self.visible && self.restarted && self.crash_tracking.predict().restart => {
                Some(format!("automatic Troubleshoot Mode restart (headless: prompt not visible), recent_crashes {crashes}"))
            }
            None => None,
        }
    }

    /// SR-F1: the requested click happened and worked (SR-O16: and the
    /// second one, if requested).
    pub fn click_ok(&self) -> bool {
        self.click.as_ref().is_some_and(Click::ok)
            && (self.then_click_requested.is_none() || self.then_click.as_ref().is_some_and(Click::ok))
    }

    /// SR-O10 `NO-START`: a startup message box other than the lockout's,
    /// then an exit by itself (no `WM_CLOSE`, no kill) before any browser
    /// window, with no `crashreporter.exe` (`updater::no_start_box`): its text.
    pub fn no_start(&self) -> Option<String> {
        if self.exit.is_none() || self.killed || self.close_ms.is_some() || self.crashreporter || !self.windows.is_empty() {
            return None;
        }
        updater::no_start_box(self.dialogs.iter())
    }

    /// The downgrade lockout: the headless message box ("last used with a
    /// newer version") or the visible downgrade window.
    pub fn lockout(&self) -> bool {
        self.downgrade_window.is_some() || self.dialogs.iter().any(|d| d.contains(updater::LOCKOUT_MESSAGE))
    }
}

/// SR-O8: the title of Firefox's Troubleshoot Mode prompt, a `MozillaWindowClass`
/// window that is not a browser window (SR-O7's territory, not a stall).
pub const TROUBLESHOOT_TITLE: &str = "Troubleshoot Mode";

/// SR-O8 (SR-O5): how far a launch got in SessionStore's startup, read from
/// its console (the SessionStore logger of `SESSION_USER_JS`, lines
/// `<epoch ms>\tSessionStore\t<LEVEL>\t<message>`) and `sessionCheckpoints.json`.
/// `SessionStore.initSession` runs only once the first browser window's
/// `browser-delayed-startup-finished` has fired, i.e. after its first
/// `MozAfterPaint` (`browser-init.js` `onLoad`); a window that never paints
/// (fully occluded: `CanonicalBrowsingContext::RecomputeAppWindowVisibility`
/// pauses its compositor) never gets there. A launch that showed a browser
/// window and was closed or killed by the harness with no `initSession` line
/// before its first shutdown line is `STALLED`: nothing was restored or
/// refused, so it is never counted as NOT-RESTORED.
#[derive(Clone, Debug, Default)]
pub struct StartupProgress {
    /// The console has SessionStore logger lines at all.
    pub session_log: bool,
    /// First `initSession` line: ms from the launch (from the first
    /// SessionStore line when the launch time is unknown), and whether it came
    /// before the first shutdown line (`onClose,` / `onQuitApplicationGranted`).
    pub init_session: Option<(i64, bool)>,
    /// The `sessionstore-windows-restored` log line, ms.
    pub windows_restored_ms: Option<i64>,
    /// The first shutdown line, ms.
    pub quit_ms: Option<i64>,
    /// `sessionCheckpoints.json` rewritten by the launch: whether it holds
    /// `sessionstore-windows-restored` (`None` = not rewritten / unreadable).
    pub checkpoint_restored: Option<bool>,
    /// A browser window was seen (`MozillaWindowClass`, not the downgrade
    /// window or the Troubleshoot Mode prompt); always true headless (no window list).
    pub browser_window: bool,
    /// The harness ended the launch (`WM_CLOSE` or kill) at (ms); `None` = it
    /// exited by itself.
    pub acted_ms: Option<u64>,
    /// How the harness ended it (`WM_CLOSE`, `kill`).
    pub acted_how: &'static str,
    /// SR-O13: the first `initSession willRestore: <bool>` line.
    pub will_restore: Option<bool>,
    /// SR-O13: tabs SessionStore set out to restore (`restoreWindow, will
    /// restore N tabs`, summed before the first shutdown line).
    pub restore_tabs: usize,
    /// SR-O13: the first `restoreWindow, will restore` line (ms).
    pub restore_began_ms: Option<i64>,
    /// SR-O13: the first `restoreWindow, createTabsForSessionRestore
    /// returned` line (ms), and whether it came before the first shutdown line.
    pub tabs_created: Option<(i64, bool)>,
    /// SR-O13: after the first `restoreWindow, will restore` line, another
    /// SessionStore line came with no `createTabsForSessionRestore returned`
    /// line before it: `#restoreWindow` is synchronous main-thread JS, so the
    /// main thread moved on without it returning, i.e. it threw (SR3's mixes:
    /// `E10SUtils.predictOriginAttributes is not a function`).
    pub restore_threw: bool,
}

/// SR-O13: a restore whose `sessionstore-windows-restored` came less than
/// this before the harness ended the launch had no time to load its tabs (on
/// an idle host the first marker request comes ~20 ms *before* that line:
/// 127 kept RESTORED launches; every kept NOT-RESTORED launch that restored
/// something had it 13 s or more before the harness's action).
pub const SLOW_MARGIN_MS: i64 = 5000;

/// SR-O13: the host's CPU load during a launch (`GetSystemTimes`: every
/// logical processor, the harness's own share included), one sample per
/// second or so of the poll loop.
#[derive(Clone, Debug, Default)]
pub struct HostLoad {
    /// (end of the sample, ms from the launch; busy %).
    pub samples: Vec<(u64, f64)>,
}

/// SR-O13: a mean busy share from this on is a starved host in the reports.
pub const STARVED_BUSY_PCT: f64 = 90.0;

impl HostLoad {
    /// Samples ending at or before `to_ms` (all if `None`).
    fn upto(&self, to_ms: Option<u64>) -> Vec<f64> {
        self.samples.iter().filter(|(at, _)| to_ms.is_none_or(|t| *at <= t + 1000)).map(|s| s.1).collect()
    }

    /// (mean, max) busy % up to `to_ms`.
    pub fn stats(&self, to_ms: Option<u64>) -> Option<(f64, f64)> {
        let v = self.upto(to_ms);
        if v.is_empty() {
            return None;
        }
        Some((v.iter().sum::<f64>() / v.len() as f64, v.iter().cloned().fold(0.0, f64::max)))
    }

    /// Short text: `mean N %, max M % (K samples)` up to `to_ms`.
    pub fn short(&self, to_ms: Option<u64>) -> String {
        match self.stats(to_ms) {
            Some((mean, max)) => format!(
                "host CPU mean {mean:.0} %, max {max:.0} % over {} s{}",
                self.upto(to_ms).len(),
                if mean >= STARVED_BUSY_PCT { ": a starved host" } else { "" }
            ),
            None => "host CPU not sampled".to_string(),
        }
    }

    /// One report line, up to the harness's action (`to_ms`) and over the launch.
    pub fn render(&self, to_ms: Option<u64>) -> String {
        let all = self.stats(None).map_or("-".to_string(), |(m, x)| format!("mean {m:.0} %, max {x:.0} %"));
        format!(
            "host CPU (SR-O13, GetSystemTimes, all logical processors): {}{}; whole launch {all}; per second: {}",
            self.short(to_ms),
            to_ms.map_or(String::new(), |t| format!(" (to the harness's action at {t} ms)")),
            self.samples.iter().map(|(_, b)| format!("{b:.0}")).collect::<Vec<_>>().join(" ")
        )
    }
}

/// SR-O13: `HostLoad` sampler, ticked from a poll loop.
pub struct HostSampler {
    last: Option<(u64, u64)>,
    last_at: Instant,
    start: Instant,
    load: HostLoad,
}

impl HostSampler {
    pub fn start(start: Instant) -> HostSampler {
        HostSampler { last: system_times(), last_at: Instant::now(), start, load: HostLoad::default() }
    }

    /// A sample if a second has passed since the last one.
    pub fn tick(&mut self) {
        if self.last_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.sample();
    }

    fn sample(&mut self) {
        let now = system_times();
        if let (Some((idle0, total0)), Some((idle1, total1))) = (self.last, now) {
            let total = total1.saturating_sub(total0);
            if total > 0 {
                let busy = 100.0 * (total - idle1.saturating_sub(idle0).min(total)) as f64 / total as f64;
                self.load.samples.push((self.start.elapsed().as_millis() as u64, busy));
            }
        }
        self.last = now;
        self.last_at = Instant::now();
    }

    pub fn finish(mut self) -> HostLoad {
        if self.last_at.elapsed() >= Duration::from_millis(300) {
            self.sample();
        }
        self.load
    }
}

/// (idle, kernel + user) in 100 ns units, summed over the logical processors.
fn system_times() -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut idle, mut kernel, mut user) = (z(), z(), z());
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let v = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    Some((v(idle), v(kernel) + v(user)))
}

impl StartupProgress {
    /// Parse the SessionStore lines of a console. `start_epoch_ms` = the
    /// launch time (ms since the Unix epoch), else times are from the first
    /// SessionStore line.
    pub fn from_console(text: &str, start_epoch_ms: Option<i64>) -> StartupProgress {
        let mut p = StartupProgress::default();
        let mut base = start_epoch_ms;
        let mut quit_seen = false;
        for line in text.lines() {
            let mut f = line.splitn(4, '\t');
            let (Some(ts), Some("SessionStore"), Some(_level), Some(msg)) = (f.next(), f.next(), f.next(), f.next()) else {
                continue;
            };
            let Ok(ts) = ts.trim().parse::<i64>() else { continue };
            p.session_log = true;
            let b = *base.get_or_insert(ts);
            let ms = ts - b;
            if p.init_session.is_none() && msg.starts_with("initSession") {
                p.init_session = Some((ms, !quit_seen));
            }
            if p.windows_restored_ms.is_none() && msg.starts_with("sessionstore-windows-restored") {
                p.windows_restored_ms = Some(ms);
            }
            if p.will_restore.is_none() {
                if let Some(rest) = msg.strip_prefix("initSession willRestore: ") {
                    p.will_restore = Some(rest.starts_with("true"));
                }
            }
            if let Some(rest) = msg.strip_prefix("restoreWindow, will restore ") {
                if !quit_seen {
                    p.restore_tabs += rest.split(' ').next().and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
                }
                p.restore_began_ms.get_or_insert(ms);
            }
            if p.tabs_created.is_none() && msg.starts_with("restoreWindow, createTabsForSessionRestore returned") {
                p.tabs_created = Some((ms, !quit_seen));
            } else if p.tabs_created.is_none() && p.restore_began_ms.is_some() && !msg.starts_with("restoreWindow, will restore ") {
                p.restore_threw = true;
            }
            if !quit_seen && (msg.starts_with("onClose,") || msg.starts_with("onQuitApplicationGranted")) {
                quit_seen = true;
                p.quit_ms = Some(ms);
            }
        }
        p
    }

    /// The launch's own record: the console, the checkpoints (if rewritten
    /// since `start_sys`), the windows seen and when the harness acted.
    pub fn of_launch(
        console: &str,
        profile: &Path,
        start_sys: SystemTime,
        visible: bool,
        windows: &[String],
        acted: Option<(u64, &'static str)>,
    ) -> StartupProgress {
        let epoch = start_sys.duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_millis() as i64);
        let mut p = StartupProgress::from_console(console, epoch);
        let cp = profile.join("sessionCheckpoints.json");
        p.checkpoint_restored = if written_since(&cp, start_sys) {
            fs::read(&cp)
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .map(|v| v.get("sessionstore-windows-restored").and_then(serde_json::Value::as_bool) == Some(true))
        } else {
            None
        };
        p.browser_window = !visible
            || windows
                .iter()
                .any(|w| w.strip_prefix("MozillaWindowClass: ").is_some_and(|t| !t.contains(TROUBLESHOOT_TITLE)));
        p.acted_ms = acted.map(|a| a.0);
        p.acted_how = acted.map_or("", |a| a.1);
        p
    }

    /// `initSession` logged before the first shutdown line.
    pub fn initialized(&self) -> bool {
        self.init_session.is_some_and(|(_, before_quit)| before_quit)
    }

    /// STALLED (SR-O5): a browser window, ended by the harness, and no
    /// `initSession` before the shutdown; without SessionStore log lines,
    /// checkpoints rewritten without `sessionstore-windows-restored`.
    pub fn stalled(&self) -> bool {
        if !self.browser_window || self.acted_ms.is_none() {
            return false;
        }
        if self.session_log {
            !self.initialized()
        } else {
            self.checkpoint_restored == Some(false)
        }
    }

    /// SR-O13: SessionStore set out to restore tabs (`willRestore: true`, a
    /// `restoreWindow` with tabs) and the harness ended the launch before
    /// that restore had time to load them: still inside
    /// `createTabsForSessionRestore` (no `returned` line and nothing else
    /// logged after `restoreWindow`), or no `sessionstore-windows-restored`
    /// before the shutdown, or it less than `SLOW_MARGIN_MS` before the
    /// harness's action. The reason. `None` for a stall, no restore, a
    /// finished one, or one that threw (`restore_threw`: a failed restore).
    pub fn restore_unfinished(&self) -> Option<String> {
        if !self.session_log || !self.initialized() || self.will_restore != Some(true) || self.restore_tabs == 0 {
            return None;
        }
        let acted = self.acted_ms? as i64;
        let how = self.acted_how;
        let began = self.restore_began_ms.unwrap_or(0);
        match self.tabs_created {
            Some((ms, true)) => {
                let wr = self.windows_restored_ms.filter(|w| self.quit_ms.is_none_or(|q| *w <= q));
                match wr {
                    None => Some(format!(
                        "the restore of {} tab(s) created them at {ms} ms ({} ms after restoreWindow) but reached no \
sessionstore-windows-restored before the {how} at {acted} ms",
                        self.restore_tabs,
                        ms - began
                    )),
                    Some(w) if acted - w < SLOW_MARGIN_MS => Some(format!(
                        "the restore of {} tab(s) created them at {ms} ms ({} ms after restoreWindow) and reached \
sessionstore-windows-restored at {w} ms, only {} ms before the {how} at {acted} ms (< {SLOW_MARGIN_MS} ms)",
                        self.restore_tabs,
                        ms - began,
                        acted - w
                    )),
                    Some(_) => None,
                }
            }
            Some((ms, false)) => Some(format!(
                "the restore of {} tab(s) began at {began} ms and created them only at {ms} ms, after the shutdown began \
(the {how} at {acted} ms)",
                self.restore_tabs
            )),
            None if !self.restore_threw => Some(format!(
                "the restore of {} tab(s) began at {began} ms and was still creating them at the {how} at {acted} ms",
                self.restore_tabs
            )),
            None => None,
        }
    }

    /// SR-O13: one report line on the restore itself; `all_hit` = every
    /// expected marker hit arrived (then an early close is no shortfall, and
    /// `restore_unfinished` is not quoted).
    pub fn restore_render(&self, all_hit: bool) -> String {
        if !self.session_log {
            return "restore (SR-O13): no SessionStore log lines".to_string();
        }
        let will = match self.will_restore {
            Some(b) => format!("willRestore {b}"),
            None => "no initSession willRestore line".to_string(),
        };
        let began = self.restore_began_ms.map_or(String::new(), |ms| format!(", {} tab(s) from {ms} ms", self.restore_tabs));
        let created = match self.tabs_created {
            Some((ms, before)) => format!(
                ", tabs created at {ms} ms (+{} ms){}",
                ms - self.restore_began_ms.unwrap_or(ms),
                if before { "" } else { " after the shutdown began" }
            ),
            None if self.restore_threw => {
                ", tabs NOT created: restoreWindow threw (SessionStore went on with no createTabsForSessionRestore returned line)".to_string()
            }
            None if self.restore_began_ms.is_some() => {
                ", tabs NOT created yet (no createTabsForSessionRestore returned line, nothing logged after restoreWindow)".to_string()
            }
            None => String::new(),
        };
        let wr = self.windows_restored_ms.map_or(", no sessionstore-windows-restored".to_string(), |ms| format!(", sessionstore-windows-restored at {ms} ms"));
        let quit = self.quit_ms.map_or(String::new(), |ms| format!(", first shutdown line at {ms} ms"));
        let state = match self.restore_unfinished() {
            Some(r) if !all_hit => format!("; UNFINISHED: {r}"),
            _ => String::new(),
        };
        format!("restore (SR-O13): {will}{began}{created}{wr}{quit}{state}")
    }

    /// One report line.
    pub fn render(&self) -> String {
        let cp = match self.checkpoint_restored {
            Some(true) => "sessionCheckpoints.json has sessionstore-windows-restored",
            Some(false) => "sessionCheckpoints.json WITHOUT sessionstore-windows-restored",
            None => "sessionCheckpoints.json not rewritten by the launch",
        };
        let acted = self.acted_ms.map_or(String::new(), |ms| format!(" before the {} at {ms} ms", self.acted_how));
        if self.stalled() {
            let late = match self.init_session {
                Some((ms, false)) => format!(" (initSession only at {ms} ms, after the shutdown began)"),
                _ => String::new(),
            };
            return format!(
                "delayed startup: STALLED (SR-O5): a browser window but no SessionStore initSession{acted}{late}; {cp}: \
the first window's delayed startup never finished (no first paint), so nothing was restored or refused"
            );
        }
        if !self.session_log {
            return format!("delayed startup: no SessionStore log lines in the console; {cp}");
        }
        let init = match self.init_session {
            Some((ms, true)) => format!("initSession at {ms} ms"),
            Some((ms, false)) => format!("initSession only at {ms} ms, after the shutdown began"),
            None => "NO initSession".to_string(),
        };
        let restored = self.windows_restored_ms.map_or(String::new(), |ms| format!(", sessionstore-windows-restored at {ms} ms"));
        let why = if self.initialized() {
            ""
        } else if !self.browser_window {
            " (no browser window: not judged a stall)"
        } else {
            " (exited by itself: not judged a stall)"
        };
        format!("delayed startup: {init}{restored}{why}; {cp}")
    }
}

/// Debugging `--stall-check <PATH>...` (SR-O8): `StartupProgress::from_console`
/// on every `console-*.txt` under PATH (files, or directories searched two
/// levels down); a console with SessionStore lines and no `initSession`
/// before its first shutdown line is `STALLED`. The window gate and the
/// verdict precedence (lockout, no start, crash, early exit) need the launch
/// record, so they are not applied here. SR-O13: a `restore` column, the
/// `restore_unfinished` rule with the first shutdown line standing for the
/// harness's action (a starved host handles a `WM_CLOSE` late, so this
/// over-states the margin): `-` (no restore attempted), `ok`, `threw`, or
/// the unfinished kinds `creating` (tabs not created), `no-wr` (no
/// `sessionstore-windows-restored` before the shutdown), `short:<ms>`
/// (it, then the shutdown within `SLOW_MARGIN_MS`). `SLOW` also needs no
/// marker hit, which only the launch record has: a RESTORED launch closed
/// 2 s after its first recovery write shows `short:` too. Exit 0.
pub fn stall_check_cmd(paths: &[PathBuf]) -> Result<std::process::ExitCode, String> {
    fn collect(p: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if p.is_file() {
            out.push(p.to_path_buf());
            return;
        }
        let Ok(rd) = fs::read_dir(p) else { return };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for e in entries {
            let name = e.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if e.is_file() && name.starts_with("console-") && name.ends_with(".txt") {
                out.push(e);
            } else if e.is_dir() && depth > 0 {
                collect(&e, depth - 1, out);
            }
        }
    }
    let mut files = Vec::new();
    for p in paths {
        collect(p, 2, &mut files);
    }
    if files.is_empty() {
        return Err("--stall-check: no console-*.txt found".to_string());
    }
    let (mut stalled, mut ok, mut nolog, mut unfinished) = (0, 0, 0, 0);
    for f in &files {
        let text = fs::read(f).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let mut p = StartupProgress::from_console(&text, None);
        p.acted_ms = p.quit_ms.map(|q| q.max(0) as u64);
        p.acted_how = "first shutdown line";
        let restore = if p.will_restore != Some(true) || p.restore_tabs == 0 || !p.initialized() {
            "-".to_string()
        } else if p.restore_unfinished().is_none() {
            if p.restore_threw && p.tabs_created.is_none() { "threw" } else { "ok" }.to_string()
        } else {
            unfinished += 1;
            match (p.tabs_created, p.windows_restored_ms.filter(|w| p.quit_ms.is_none_or(|q| *w <= q)), p.quit_ms) {
                (Some((_, true)), Some(w), Some(q)) => format!("short:{}ms", q - w),
                (Some((_, true)), _, _) => "no-wr".to_string(),
                _ => "creating".to_string(),
            }
        };
        let state = if !p.session_log {
            nolog += 1;
            "NO-LOG"
        } else if p.initialized() {
            ok += 1;
            "ok"
        } else {
            stalled += 1;
            "STALLED"
        };
        let ms = |v: Option<i64>| v.map_or("-".to_string(), |m| format!("+{m}"));
        println!(
            "{state:<8} initSession {:<8} windows-restored {:<8} quit {:<8} restore {restore:<10} {}",
            ms(p.init_session.map(|i| i.0)),
            ms(p.windows_restored_ms),
            ms(p.quit_ms),
            f.display()
        );
    }
    println!(
        "{} console(s): {stalled} STALLED, {ok} ok, {nolog} without SessionStore lines; restore unfinished at the first shutdown line (SR-O13 creating / no-wr / short, no marker hits read): {unfinished} (times from the first SessionStore line)",
        files.len()
    );
    Ok(std::process::ExitCode::SUCCESS)
}

pub(crate) fn written_since(path: &Path, since: SystemTime) -> bool {
    fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|t| t >= since)
}

/// `sessionCheckpoints.json` written after `since` and holding
/// `sessionstore-final-state-write-complete: true` (SR-C1).
pub(crate) fn final_write_complete_since(profile: &Path, since: SystemTime) -> bool {
    let path = profile.join("sessionCheckpoints.json");
    written_since(&path, since)
        && fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("sessionstore-final-state-write-complete").and_then(serde_json::Value::as_bool))
            == Some(true)
}

/// SR-C1's CLEAN-THEN-KILLED rule, checked when a `Clean` exit is killed
/// `CLOSE_TIMEOUT` after `WM_CLOSE`: `sessionstore.jsonlz4` written after
/// `since` and `final_write_complete_since`. Shared by `session_launch` and
/// the `--stray-exit close` stray (SR-O11, `stray_session::end_stray`).
pub(crate) fn final_write_done_since(profile: &Path, since: SystemTime) -> bool {
    written_since(&profile.join("sessionstore.jsonlz4"), since) && final_write_complete_since(profile, since)
}

/// The seeded paths of a session file's open tabs, if it decodes.
pub(crate) fn seeded_in(path: &Path) -> Option<BTreeSet<String>> {
    let data = fs::read(path).ok()?;
    let json = session::mozlz4_decode(&data).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&json).ok()?;
    Some(session::summarize(&v).state.seeded())
}

/// SR-E2 `--profile-root`: where the console files go when the profile's
/// parent is on the small volume (a console on a full volume would lose the
/// very write errors under test). Set once, by `--session-seq`.
static CONSOLE_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// SR2-run `--drop-window-geometry`: remove the `main-window` entry of
/// `browser.xhtml` from the profile's `xulstore.json` before every session
/// launch. SR-O5: a launch whose profile holds the persisted geometry
/// (`screenX`/`screenY`/`width`/`height`/`sizemode`, written by a visible
/// launch closed with `WM_CLOSE`, e.g. a `--stray-visible` stray) may open a
/// window that never finishes delayed startup on this host (SessionStore
/// never initializes); the same profile without the entry starts normally.
static DROP_GEOMETRY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_drop_window_geometry() {
    DROP_GEOMETRY.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Remove `main-window` from `profile/xulstore.json`; returns the removed
/// entry's JSON (`None` if there was none or the file is absent / unreadable).
pub fn drop_main_window(profile: &Path) -> Result<Option<String>, String> {
    let path = profile.join("xulstore.json");
    let Ok(bytes) = fs::read(&path) else { return Ok(None) };
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return Ok(None) };
    let removed = v
        .get_mut("chrome://browser/content/browser.xhtml")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|doc| doc.remove("main-window"));
    let Some(removed) = removed else { return Ok(None) };
    let text = serde_json::to_string(&v).map_err(|e| format!("{}: {e}", path.display()))?;
    fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(Some(removed.to_string()))
}

/// SR-O18: the `main-window` entry of `browser.xhtml` in a profile's
/// `xulstore.json` as a launch is about to read it (after
/// `--drop-window-geometry`). Sized = `width` and `height` both non-empty:
/// `BrowserGlue._earlyBlankFirstPaint` (140-157 alike) then shows the early
/// blank window (`browser.startup.blankWindow`, default on), the SR-O5 stall
/// trigger; without them ("the clean profile case") it shows none.
#[derive(Clone, Debug, Default)]
pub struct WindowGeometry {
    /// `xulstore.json` exists and parses.
    pub file: bool,
    /// The entry's JSON, if any.
    pub entry: Option<String>,
    pub sized: bool,
}

impl WindowGeometry {
    pub fn read(profile: &Path) -> WindowGeometry {
        let Ok(bytes) = fs::read(profile.join("xulstore.json")) else { return WindowGeometry::default() };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return WindowGeometry::default() };
        let entry = v.get("chrome://browser/content/browser.xhtml").and_then(|d| d.get("main-window"));
        let attr = |k: &str| entry.and_then(|e| e.get(k)).and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty());
        WindowGeometry { file: true, entry: entry.map(|e| e.to_string()), sized: attr("width") && attr("height") }
    }

    pub fn render(&self) -> String {
        match (&self.entry, self.file) {
            (Some(e), _) if self.sized => {
                format!("xulstore.json main-window at the spawn (SR-O18): {e}: sized (early blank window, unless browser.startup.blankWindow is off)")
            }
            (Some(e), _) => format!("xulstore.json main-window at the spawn (SR-O18): {e}: not sized (no early blank window)"),
            (None, true) => "xulstore.json main-window at the spawn (SR-O18): none (no early blank window)".to_string(),
            (None, false) => "xulstore.json main-window at the spawn (SR-O18): no xulstore.json (no early blank window)".to_string(),
        }
    }
}

/// SR6b-run: a hook run once just before the next `session_launch`'s spawn,
/// after the harness's own profile edits (`user.js`, `xulstore.json`, the
/// console file): `--session-seq`'s per-step filler level (`+free=` /
/// `+hold=` / `+unfill`, `profile_root::StepFill`). An error fails the launch.
type PreSpawn = Box<dyn FnOnce() -> Result<(), String> + Send>;
static PRE_SPAWN: std::sync::Mutex<Option<PreSpawn>> = std::sync::Mutex::new(None);

pub fn set_pre_spawn(f: PreSpawn) {
    *PRE_SPAWN.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// Disarm a `set_pre_spawn` hook no launch took (a launch that never spawned).
pub fn clear_pre_spawn() {
    *PRE_SPAWN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// SR-O9: `MOZ_PURGE_CACHES=1` in the environment of the next
/// `session_launch` only (`--session-seq`'s `+purge`, the sweep's
/// `--session-relaunch-purge`); taken (and cleared) at the start of that
/// launch, so a launch that fails early does not pass it on.
static PURGE_NEXT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_purge_next() {
    PURGE_NEXT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The environment variable Firefox reads to purge the startup cache
/// (`XRE_mainStartup`: `CheckArg("purgecaches") || PR_GetEnv("MOZ_PURGE_CACHES")
/// || lastStartupWasCrash || gSafeMode` -> `cachesOK = false`).
pub const PURGE_ENV: &str = "MOZ_PURGE_CACHES";

/// SR-O9: the startup cache at a session launch. A real user keeps the
/// profile's cache across an update in place that does not change the
/// version stamp (SR4/SR3: it is not keyed on `omni.ja`), so a purged launch
/// is the harness's choice, recorded here, never the default.
#[derive(Clone, Debug, Default)]
pub struct CachePurge {
    /// `MOZ_PURGE_CACHES=1` set by the harness for this launch (`set_purge_next`).
    pub requested: bool,
    /// `MOZ_PURGE_CACHES` in the harness's own environment, inherited by every
    /// launch (the pre-SR-O9 way, SR2/SR3/SR4-run): its value.
    pub inherited: Option<String>,
    /// `<profile>/.startup-incomplete` present before the launch: Firefox
    /// takes the last startup for a crash and purges the cache itself.
    pub canary: bool,
    /// `compatibility.ini` written by the launch: Firefox's `WriteVersion`,
    /// called only in the branch that invalidates the startup cache (not
    /// `cachesOK`: the purge above; or a version / install path change).
    pub compat_rewritten: bool,
}

impl CachePurge {
    /// Table label: `purge` (set for this launch), `purge(env)` (inherited),
    /// `ff-purged` (not asked, but `compatibility.ini` rewritten), `kept`.
    pub fn short(&self) -> &'static str {
        if self.requested {
            "purge"
        } else if self.inherited.is_some() {
            "purge(env)"
        } else if self.compat_rewritten {
            "ff-purged"
        } else {
            "kept"
        }
    }

    /// One report line.
    pub fn render(&self) -> String {
        let compat = if self.compat_rewritten {
            "compatibility.ini rewritten by the launch (Firefox invalidated the cache)"
        } else {
            "compatibility.ini NOT rewritten by the launch"
        };
        let canary = if self.canary { "; .startup-incomplete was there before the launch (last startup = a crash: Firefox purges)" } else { "" };
        let inherited = |v: &str| format!("{PURGE_ENV}={v} inherited from the harness's own environment");
        match (self.requested, &self.inherited) {
            (true, inh) => format!(
                "startup cache: PURGED, {PURGE_ENV}=1 set for this launch (+purge / --session-relaunch-purge){}; {compat}{canary}",
                inh.as_deref().map_or(String::new(), |v| format!(", also {}", inherited(v)))
            ),
            (false, Some(v)) => format!("startup cache: PURGED, {} (not +purge: every launch of this run); {compat}{canary}", inherited(v)),
            (false, None) if self.compat_rewritten => {
                format!("startup cache: not purged by the harness ({PURGE_ENV} unset), but {compat}{canary}")
            }
            (false, None) => format!(
                "startup cache: KEPT, not purged by the harness ({PURGE_ENV} unset) and {compat} (the profile's cache \
was used, or the launch stopped before Firefox's cache check){canary}"
            ),
        }
    }
}

pub fn set_console_dir(dir: PathBuf) {
    let _ = CONSOLE_DIR.set(dir);
}

/// The directory of `profile`'s console files: `set_console_dir`'s, else the
/// profile's parent.
pub fn console_dir(profile: &Path) -> PathBuf {
    CONSOLE_DIR.get().cloned().unwrap_or_else(|| profile.parent().unwrap_or(profile).to_path_buf())
}

/// Launch `install\firefox.exe` on `profile` with `urls` (one tab each) and
/// end it as `exit` says (module doc). `visible` = `--wait-for-browser`
/// instead of `--headless` (`Clean` needs a window: refused headless).
/// `expect` = the URLs whose marker hits settle the launch (`urls` for a
/// launch that opens them, a seed's for one that should restore it). Once
/// settled without every expected hit (a launch that did not restore them
/// all), `Clean` / `KillAfterWrite` act on any recovery write after the start.
/// `label` names the console file, `<profile's parent>/console-<label>.txt`
/// (`console_dir`: SR-E2 moves it off a `--profile-root` volume).
/// `SESSION_USER_JS` is added to the profile's `user.js` if missing.
/// SR-F1 `click` (visible only): the named button of the downgrade window
/// (instead of its `WM_CLOSE`; `WM_CLOSE` still if the click fails or the
/// window stays 10 s) or of an `about:sessionrestore` browser window (title
/// `Restore Session ...`), invoked once through UI Automation (`uia.rs`).
#[allow(clippy::too_many_arguments)]
pub fn session_launch(
    install: &Path,
    profile: &Path,
    urls: &[String],
    expect: &[String],
    exit: SessionExit,
    visible: bool,
    label: &str,
    extra_args: &[&str],
    click: Option<&ClickSpec>,
) -> Result<SessionLaunch, String> {
    // SR-O9: the purge request belongs to this launch, whatever happens to it.
    let purge_requested = PURGE_NEXT.swap(false, std::sync::atomic::Ordering::Relaxed);
    if exit.is_clean() && !visible {
        return Err("a clean exit needs a visible launch (WM_CLOSE on its window)".to_string());
    }
    if click.is_some() && !visible {
        return Err("a UI Automation click needs a visible launch".to_string());
    }
    if let Some(c) = click {
        c.guard()?;
    }
    let firefox = install.join("firefox.exe");
    if !firefox.exists() {
        return Err(format!("{} does not exist", firefox.display()));
    }
    crate::crash_report::check_install(install, &format!("the {label} launch's tree"))?; // SR-O24
    ensure_session_user_js(profile)?;
    let dropped_geometry =
        if DROP_GEOMETRY.load(std::sync::atomic::Ordering::Relaxed) { drop_main_window(profile)? } else { None };
    let geometry = WindowGeometry::read(profile);
    let console = console_dir(profile).join(format!("console-{label}.txt"));
    let out = fs::File::create(&console).map_err(|e| format!("create {}: {e}", console.display()))?;
    let err = out.try_clone().map_err(|e| format!("console handle: {e}"))?;

    // SR-O6: this launch cannot check for, download, stage or apply an update.
    let _update_lock = crate::update_lock::hold(install);
    let mut cmd = Command::new(&firefox);
    cmd.current_dir(install)
        .arg(if visible { "--wait-for-browser" } else { "--headless" })
        .args(["--new-instance", "--profile", &profile.to_string_lossy()])
        .args(extra_args)
        .args(urls)
        .env("MOZ_NO_REMOTE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    if purge_requested {
        cmd.env(PURGE_ENV, "1");
    }
    let cache = CachePurge {
        requested: purge_requested,
        inherited: std::env::var_os(PURGE_ENV).map(|v| v.to_string_lossy().into_owned()),
        canary: profile.join(".startup-incomplete").exists(),
        compat_rewritten: false,
    };
    // Marker port first (a `--marker-port` bind error must not leave a Firefox behind).
    updater::marker_port()?;
    // SR6b-run: the step's filler level, now that the profile edits are done.
    let pre_spawn = PRE_SPAWN.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(f) = pre_spawn {
        f()?;
    }
    // SR-O7: what the start's startup-crash check will read.
    let crash_tracking = CrashTracking::read(profile);
    let start_sys = SystemTime::now();
    let start = Instant::now();
    let mut proc = cmd.spawn().map_err(|e| format!("start {}: {e}", firefox.display()))?;
    // SR-O7: followed across a restart (module doc of `launch_tree`).
    let tree = LaunchTree::new(proc.id(), install, start_sys);
    let pre = LaunchPre {
        label: label.to_string(),
        urls: urls.to_vec(),
        expect: expect.to_vec(),
        exit,
        visible,
        console,
        dropped_geometry,
        geometry,
        cache,
        crash_tracking,
        start,
        start_sys,
    };
    Ok(drive(install, profile, pre, LaunchRoot::Spawned(&mut proc), tree, click, None))
}

/// What a launch records before its process runs (`drive`'s input).
struct LaunchPre {
    label: String,
    urls: Vec<String>,
    expect: Vec<String>,
    exit: SessionExit,
    visible: bool,
    console: PathBuf,
    dropped_geometry: Option<String>,
    geometry: WindowGeometry,
    cache: CachePurge,
    crash_tracking: CrashTracking,
    start: Instant,
    start_sys: SystemTime,
}

/// The process a launch is driven through: the one `session_launch`
/// spawned, or (SR-O12, `adopt_launch`) one started by someone else (the
/// updater's callback), opened by pid.
enum LaunchRoot<'a> {
    Spawned(&'a mut std::process::Child),
    /// pid, `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` handle (0 = not opened).
    Adopted(u32, usize),
}

impl LaunchRoot<'_> {
    fn pid(&self) -> u32 {
        match self {
            LaunchRoot::Spawned(c) => c.id(),
            LaunchRoot::Adopted(pid, _) => *pid,
        }
    }

    /// `None` = running; `Some(code)` = exited (`None` code = unknown).
    fn try_exit(&mut self) -> Option<Option<i32>> {
        use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        match self {
            LaunchRoot::Spawned(c) => match c.try_wait() {
                Ok(Some(status)) => Some(status.code()),
                Ok(None) => None,
                Err(_) => Some(None),
            },
            LaunchRoot::Adopted(_, 0) => Some(None),
            LaunchRoot::Adopted(_, h) => {
                if unsafe { WaitForSingleObject(*h as HANDLE, 0) } != WAIT_OBJECT_0 {
                    return None;
                }
                let mut code = 0u32;
                Some((unsafe { GetExitCodeProcess(*h as HANDLE, &mut code) } != 0).then_some(code as i32))
            }
        }
    }

    /// After a kill: wait for the exit.
    fn reap(&mut self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        match self {
            LaunchRoot::Spawned(c) => {
                let _ = c.wait();
            }
            LaunchRoot::Adopted(_, 0) => {}
            LaunchRoot::Adopted(_, h) => unsafe {
                WaitForSingleObject(*h as HANDLE, 5000);
            },
        }
    }
}

impl Drop for LaunchRoot<'_> {
    fn drop(&mut self) {
        if let LaunchRoot::Adopted(_, h) = self {
            if *h != 0 {
                unsafe { windows_sys::Win32::Foundation::CloseHandle(*h as windows_sys::Win32::Foundation::HANDLE) };
            }
        }
    }
}

/// SR-O12: what an adopted launch records at the first sight of its first
/// process, before Firefox reads the profile (`session_launch` does the same
/// before its spawn): the `--drop-window-geometry` edit, the startup-crash
/// bookkeeping, the `.startup-incomplete` canary, and the start times.
pub struct AdoptPre {
    pub start: Instant,
    pub start_sys: SystemTime,
    pub dropped_geometry: Option<String>,
    pub geometry: WindowGeometry,
    pub crash_tracking: CrashTracking,
    pub canary: bool,
}

/// `AdoptPre` for `profile`, now (call it as soon as the process is seen).
pub fn adopt_pre(profile: &Path, start: Instant, start_sys: SystemTime) -> AdoptPre {
    let dropped_geometry = if DROP_GEOMETRY.load(std::sync::atomic::Ordering::Relaxed) {
        drop_main_window(profile).ok().flatten()
    } else {
        None
    };
    AdoptPre {
        start,
        start_sys,
        dropped_geometry,
        geometry: WindowGeometry::read(profile),
        crash_tracking: CrashTracking::read(profile),
        canary: profile.join(".startup-incomplete").exists(),
    }
}

/// SR-O12 `--callback-visible`: drive a visible launch someone else started
/// (the updater's callback `firefox.exe`) as `session_launch`'s `Clean`:
/// settled by the `expect` hits (or 20 s), `WM_CLOSE` to its browser windows
/// `CLOSE_AFTER_WRITE` after the first recovery write, CLEAN-THEN-KILLED,
/// the downgrade window and message boxes closed, a Troubleshoot Mode
/// restart followed. `root` = the browser process (its exit code is the
/// launch's), `ignore` = processes never taken for a restart (its
/// launcher). `before_read` runs once the launch is over, before its console
/// `console-<label>.txt` is read (the callback has no stdout: its log is
/// assembled there). SR-O17: `exit` other than `Clean` (`--callback-exit`):
/// kept open then closed (`close<secs>`) or killed (`wait<secs>`, `kill`).
#[allow(clippy::too_many_arguments)]
pub fn adopt_launch(
    install: &Path,
    profile: &Path,
    root: u32,
    ignore: &[u32],
    pre: AdoptPre,
    expect: &[String],
    exit: SessionExit,
    label: &str,
    before_read: &dyn Fn(&Path),
) -> SessionLaunch {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, root) } as usize;
    let mut tree = LaunchTree::new(root, install, pre.start_sys);
    for &p in ignore {
        tree.ignore(p);
    }
    let console = console_dir(profile).join(format!("console-{label}.txt"));
    let lp = LaunchPre {
        label: label.to_string(),
        urls: Vec::new(),
        expect: expect.to_vec(),
        exit,
        visible: true,
        console: console.clone(),
        dropped_geometry: pre.dropped_geometry,
        geometry: pre.geometry,
        cache: CachePurge {
            requested: false,
            inherited: std::env::var_os(PURGE_ENV).map(|v| v.to_string_lossy().into_owned()),
            canary: pre.canary,
            compat_rewritten: false,
        },
        crash_tracking: pre.crash_tracking,
        start: pre.start,
        start_sys: pre.start_sys,
    };
    let read = move || before_read(&console);
    drive(install, profile, lp, LaunchRoot::Adopted(root, h), tree, None, Some(&read))
}

/// The launch's poll loop and its record (`session_launch`, `adopt_launch`).
fn drive(
    install: &Path,
    profile: &Path,
    pre: LaunchPre,
    mut root: LaunchRoot,
    mut tree: LaunchTree,
    click: Option<&ClickSpec>,
    before_read: Option<&dyn Fn()>,
) -> SessionLaunch {
    let LaunchPre {
        label,
        urls,
        expect,
        exit,
        visible,
        console,
        dropped_geometry,
        geometry,
        mut cache,
        crash_tracking,
        start,
        start_sys,
    } = pre;
    let expected: BTreeSet<String> = expect.iter().filter_map(|u| seed_path(u)).collect();
    let recovery = profile.join("sessionstore-backups").join("recovery.jsonlz4");
    let clean = profile.join("sessionstore.jsonlz4");
    let compat = profile.join("compatibility.ini");
    let pid = root.pid();
    let mut launcher_exit: Option<(Option<i32>, u64)> = None;
    let mut troubleshoot_prompt: Option<TroubleshootPrompt> = None;
    let mut prompt_closed_at: Option<Instant> = None;
    let ms = |t: Instant| t.saturating_duration_since(start).as_millis() as u64;

    let mut settled_ms: Option<u64> = None;
    let mut close_at: Option<Instant> = None;
    let mut closed_windows = 0usize;
    let mut close_reposted = false;
    let mut clean_exit_failed: Option<String> = None;
    let mut recovery_ms: Option<u64> = None;
    let mut recovery_any_ms: Option<u64> = None;
    let mut downgrade_window: Option<String> = None;
    let mut windows: Vec<String> = Vec::new();
    let mut dialogs: Vec<String> = Vec::new();
    let mut killed = false;
    let mut final_write_then_killed = false;
    let mut hang: Option<crate::hang::HangCapture> = None;
    let mut clicked: Option<Click> = None;
    // SR-O16: the second click of `+click=Open+click=<button>`.
    let mut then_clicked: Option<Click> = None;
    // The downgrade window may be closed by the harness from then on (no
    // click requested: at once; click failed: at once; else 10 s after it).
    let mut downgrade_close_from: Option<Instant> = if click.is_none() { Some(start) } else { None };
    let mut host = HostSampler::start(start);
    let code = loop {
        host.tick();
        let mut pids = tree.poll(ms(Instant::now()));
        if launcher_exit.is_none() {
            if let Some(c) = root.try_exit() {
                launcher_exit = Some((c, ms(Instant::now())));
                // One more look: the restart process, if any, is up by now.
                pids = tree.poll(ms(Instant::now()));
            }
        }
        if let Some((c, _)) = launcher_exit {
            if !tree.alive() {
                // SR-O7: the exit of the process the launch ended with.
                break match tree.followed() {
                    Some(r) => r.exit.map(|e| e.0),
                    None => c,
                };
            }
        }
        let now = Instant::now();
        let elapsed = now.duration_since(start);
        if let Some((hwnd, t)) = updater::find_dialog_in(pids.clone()) {
            if !dialogs.contains(&t) {
                dialogs.push(t);
            }
            updater::close_dialog(hwnd);
        }
        let mut moz = if visible { updater::find_moz_windows_in(pids.clone()) } else { Vec::new() };
        // SR-O7: the Troubleshoot Mode prompt: recorded, then closed (= quit),
        // or `+click=Open` continues into Troubleshoot Mode; not a browser window.
        let (prompts, rest): (Vec<_>, Vec<_>) = moz.into_iter().partition(|(_, _, title)| title.contains(TROUBLESHOOT_TITLE));
        moz = rest;
        for (hwnd, class, title) in &prompts {
            let w = format!("{class}: {title}");
            if !windows.contains(&w) {
                windows.push(w.clone());
            }
            if troubleshoot_prompt.is_none() {
                let seen_ms = ms(Instant::now());
                let text = updater::uia_text(*hwnd, Duration::from_secs(10));
                let mut t = TroubleshootPrompt { window: w, text, seen_ms, in_restart: tree.restarted(), closes: 0, continued: false };
                if let (Some(spec), None) = (click.filter(|c| c.is_troubleshoot()), clicked.as_ref()) {
                    let mut c = uia::click_button(*hwnd, &format!("the Troubleshoot Mode prompt ({class}: {title})"), spec, uia::CLICK_TIMEOUT, start);
                    if c.ok() {
                        c.after = Some(uia::observe_after(*hwnd, title));
                        t.continued = true;
                    }
                    clicked = Some(c);
                }
                troubleshoot_prompt = Some(t);
            }
            let t = troubleshoot_prompt.as_mut().expect("set above");
            if !t.continued && prompt_closed_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
                updater::close_dialog(*hwnd);
                t.closes += 1;
                prompt_closed_at = Some(Instant::now());
            }
        }
        // The downgrade window: record and close it (WM_CLOSE = its cancel =
        // quit, never "Create New Profile"), or SR-F1 click the requested
        // button; it is not a browser window.
        let (downgrade, rest): (Vec<_>, Vec<_>) =
            moz.into_iter().partition(|(_, _, title)| title.contains(updater::DOWNGRADE_TITLE));
        moz = rest;
        for (hwnd, class, title) in &downgrade {
            if downgrade_window.is_none() {
                downgrade_window = Some(format!("{class}: {title}"));
            }
            if let (Some(spec), None) = (click, clicked.as_ref()) {
                let mut c = uia::click_button(
                    *hwnd,
                    &format!("the downgrade window ({class}: {title})"),
                    spec,
                    uia::CLICK_TIMEOUT,
                    start,
                );
                downgrade_close_from = Some(if c.ok() {
                    c.after = Some(uia::observe_after(*hwnd, title));
                    Instant::now() + Duration::from_secs(10)
                } else {
                    Instant::now()
                });
                clicked = Some(c);
            }
            if downgrade_close_from.is_some_and(|t| Instant::now() >= t) {
                if let Some(c) = clicked.as_mut() {
                    c.fallback_close = true;
                }
                updater::close_dialog(*hwnd);
            }
        }
        // SR-F1: about:sessionrestore (the crash-loop interstitial); SR-O16:
        // or the second click of `+click=Open+click=<button>`, once `Open` worked.
        let restore_click = match click {
            Some(c) if c.is_troubleshoot() => {
                c.then.as_deref().filter(|_| clicked.as_ref().is_some_and(Click::ok) && then_clicked.is_none())
            }
            Some(c) => Some(c).filter(|_| clicked.is_none()),
            None => None,
        };
        if let Some(spec) = restore_click {
            if let Some((hwnd, class, title)) = moz
                .iter()
                .find(|(_, class, title)| class == "MozillaWindowClass" && title.starts_with(uia::SESSIONRESTORE_TITLE))
            {
                let w = format!("{class}: {title}");
                if !windows.contains(&w) {
                    windows.push(w);
                }
                let mut c = uia::click_button(*hwnd, &format!("about:sessionrestore ({class}: {title})"), spec, uia::CLICK_TIMEOUT, start);
                if c.ok() {
                    c.after = Some(uia::observe_after(*hwnd, title));
                }
                if click.is_some_and(|c| c.is_troubleshoot()) {
                    then_clicked = Some(c);
                } else {
                    clicked = Some(c);
                }
                moz = updater::find_moz_windows_in(pids.clone())
                    .into_iter()
                    .filter(|(_, _, title)| !title.contains(updater::DOWNGRADE_TITLE) && !title.contains(TROUBLESHOOT_TITLE))
                    .collect();
            }
        }
        for (_, class, title) in &moz {
            let w = format!("{class}: {title}");
            if !title.trim().is_empty() && !windows.contains(&w) {
                windows.push(w);
            }
        }
        if settled_ms.is_none() && !expected.is_empty() {
            let hits = updater::marker_hits(SEED_PATH_PREFIX, start);
            if expected.iter().all(|p| hits.iter().any(|h| &h.path == p)) {
                settled_ms = Some(ms(now));
            }
        }
        let settled = settled_ms.is_some() || elapsed >= SETTLE_TIMEOUT;
        if recovery_ms.is_none()
            && written_since(&recovery, start_sys)
            && (expected.is_empty() || seeded_in(&recovery).is_some_and(|s| expected.is_subset(&s)))
        {
            recovery_ms = Some(ms(now));
        }
        if recovery_any_ms.is_none() && written_since(&recovery, start_sys) {
            recovery_any_ms = Some(ms(now));
        }
        // The write to act on: the one holding the expected URLs; once settled
        // without every expected hit, any write after the start.
        let write_ms = if settled && settled_ms.is_none() { recovery_ms.or(recovery_any_ms) } else { recovery_ms };
        let mut kill = false;
        match exit {
            SessionExit::Clean | SessionExit::CloseAfter(_) => {
                // Settled, then the first recovery write (+ CLOSE_AFTER_WRITE), or 20 s;
                // SR-O17 `close<secs>`: settled and `secs` from the start.
                let (ready, no_window_at) = match exit {
                    SessionExit::CloseAfter(d) => (settled && elapsed >= d, d.max(SETTLE_TIMEOUT) + NO_WINDOW_TIMEOUT),
                    _ => (
                        settled
                            && (write_ms.is_some_and(|w| ms(now) >= w + CLOSE_AFTER_WRITE.as_millis() as u64)
                                || elapsed >= SETTLE_TIMEOUT),
                        SETTLE_TIMEOUT + NO_WINDOW_TIMEOUT,
                    ),
                };
                let browser: Vec<usize> =
                    moz.iter().filter(|(_, class, _)| class == "MozillaWindowClass").map(|(h, _, _)| *h).collect();
                match close_at {
                    None if ready && !browser.is_empty() => {
                        for h in &browser {
                            updater::close_dialog(*h);
                        }
                        closed_windows = browser.len();
                        close_at = Some(now);
                    }
                    None if ready && elapsed >= no_window_at => {
                        clean_exit_failed = Some("no browser window to close".to_string());
                        kill = true;
                    }
                    None => {}
                    Some(at) => {
                        let since = now.duration_since(at);
                        if since >= HANG_CAPTURE_AFTER && hang.is_none() {
                            // SR-O1: the slow tree's state, HANG_CAPTURE_AFTER after
                            // WM_CLOSE (no kill: the natural cases exit by themselves
                            // ~30 s after WM_CLOSE).
                            let dir = console.with_file_name(format!("hang-{label}"));
                            hang = Some(crate::hang::capture(&label, &pids, profile, &console, &dir, ms(now), since));
                        }
                        if since >= CLOSE_TIMEOUT {
                            clean_exit_failed = Some(format!("no exit {} s after WM_CLOSE (killed)", CLOSE_TIMEOUT.as_secs()));
                            // The CLEAN-THEN-KILLED rule at the kill (on a slow host
                            // the final write can land late).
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
            SessionExit::KillAfterWrite => kill = write_ms.is_some() || elapsed >= WRITE_TIMEOUT,
            SessionExit::Wait(d) => kill = elapsed >= d,
        }
        if kill {
            updater::kill_tree(pid);
            tree.kill();
            root.reap();
            killed = true;
            break None;
        }
        thread::sleep(Duration::from_millis(100));
    };
    let end_ms = ms(Instant::now());
    let host = host.finish();
    // A clean exit: let the content processes go by themselves first.
    let mut drained = Vec::new();
    if !killed {
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        loop {
            drained = processes_in(install);
            if drained.is_empty() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
    let teardown = updater::teardown_in(install);
    let (crashreporter, crash_helpers) = (teardown.crash, teardown.helpers);
    updater::cleanup_firefox_registrations(install);
    let mut leftover = processes_in(install);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !leftover.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
        leftover = processes_in(install);
    }

    cache.compat_rewritten = written_since(&compat, start_sys);
    let hits = updater::marker_hits(SEED_PATH_PREFIX, start)
        .into_iter()
        .map(|h| SessionHit { ms: ms(h.at), path: h.path, owner: h.owner })
        .collect();
    if let Some(f) = before_read {
        f();
    }
    let text = fs::read(&console).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let console_lines = text.lines().filter(|l| !l.trim().is_empty()).count();
    let session_lines = text
        .lines()
        .filter(|l| ["SessionStore", "SessionFile", "SessionStartup", "SessionWriter"].iter().any(|k| l.contains(k)))
        .count();
    let acted = match (close_at, killed) {
        (Some(at), _) => Some((ms(at), "WM_CLOSE")),
        (None, true) => Some((end_ms, "kill")),
        (None, false) => None,
    };
    let mut startup = StartupProgress::of_launch(&text, profile, start_sys, visible, &windows, acted);
    let restarted = tree.restarted();
    // SR-O7: a headless automatic Troubleshoot Mode restart waits in its
    // (invisible, modal) prompt: no browser window, so not a stall.
    if !visible && restarted && crash_tracking.predict().restart {
        startup.browser_window = false;
    }
    let restart_render = tree.render(launcher_exit);
    drop(tree);
    SessionLaunch {
        label,
        exit_mode: exit,
        visible,
        urls,
        expected: expect,
        exit: code,
        killed,
        settled_ms,
        hits,
        close_ms: close_at.map(ms),
        closed_windows,
        close_reposted,
        end_ms,
        clean_exit_failed,
        final_write_then_killed,
        hang,
        clean_written: written_since(&clean, start_sys),
        recovery_ms,
        recovery_any_ms,
        recovery_written: written_since(&recovery, start_sys),
        downgrade_window,
        click_requested: click.map(|c| c.requested.clone()),
        click: clicked,
        then_click_requested: click.and_then(|c| c.then.as_ref()).map(|t| t.requested.clone()),
        then_click: then_clicked,
        windows,
        dialogs,
        crashreporter,
        crash_helpers,
        console,
        console_lines,
        session_lines,
        leftover,
        drained,
        dropped_geometry,
        geometry,
        cache,
        startup,
        host,
        crash_tracking,
        restarted,
        restart_render,
        troubleshoot_prompt,
    }
}

/// Processes whose image is under `dir` ("name (pid N)"), none killed.
pub(crate) fn processes_in(dir: &Path) -> Vec<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};

    let mut prefix = dir.to_string_lossy().to_lowercase();
    if !prefix.ends_with('\\') {
        prefix.push('\\');
    }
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
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, e.th32ProcessID);
                if !h.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0
                        && OsString::from_wide(&buf[..len as usize]).to_string_lossy().to_lowercase().starts_with(&prefix)
                    {
                        let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                        out.push(format!("{} (pid {})", String::from_utf16_lossy(&e.szExeFile[..n]), e.th32ProcessID));
                    }
                    CloseHandle(h);
                }
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// Which of `SESSION_USER_JS`'s prefs `prefs.js` holds (SR-B2 step 5:
/// "user.js prefs are copied into prefs.js").
fn user_js_in_prefs(profile: &Path) -> (Vec<&'static str>, Vec<&'static str>) {
    let prefs = session::PrefsFile::read(&profile.join("prefs.js"));
    session_user_js_prefs().into_iter().partition(|p| prefs.raw(p).is_some())
}

/// `--session-launch <EXIT>[,<EXIT>...]` (SR-B2): copy the FROM tree to
/// `<dir>/install`, then one launch per exit mode, each on a fresh session
/// profile `<dir>/profile-<i>-<exit>/` with `n` marker URLs. Checks per mode
/// (the SR-B2 acceptance), `session-launch.txt`; exit 0 if every check holds.
pub fn session_launch_test(
    dir: &Path,
    from_base: &Path,
    exits: &[(SessionExit, bool)],
    n: usize,
) -> Result<std::process::ExitCode, String> {
    println!("\n== Session launches (SR-B2) in {} ==", dir.display());
    updater::remove_tree_retry(dir)?;
    let install = dir.join("install");
    updater::copy_tree(from_base, &install)?;
    let run = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let urls = session_urls(&run, n)?;
    let mut out = String::new();
    let mut log = |s: String| {
        print!("{s}");
        out.push_str(&s);
    };
    log(format!(
        "install: {} (copy of {})\nmarker port: {}\nURLs:\n{}",
        install.display(),
        from_base.display(),
        updater::marker_port()?,
        urls.iter().map(|u| format!("  {u}\n")).collect::<String>()
    ));
    let expected = ExpectedSeed {
        paths: urls.iter().filter_map(|u| seed_path(u)).collect(),
        source: "the launch's URLs".to_string(),
    };
    let mut pass = true;
    let mut prefs_fact: Option<String> = None;
    for (i, (exit, visible)) in exits.iter().enumerate() {
        let label = format!("{}-{}{}", i + 1, exit.label(), if *visible { "" } else { "-headless" });
        let profile = dir.join(format!("profile-{label}"));
        new_session_profile(&profile)?;
        log(format!("\n[{}] {} launch, exit {} on {}\n", i + 1, if *visible { "visible" } else { "headless" }, exit.label(), profile.display()));
        let r = session_launch(&install, &profile, &urls, &urls, *exit, *visible, &label, &[], None)?;
        log(r.render());
        let ps = ProfileSessions::read(&profile);
        let file_seeded = |key: &str| {
            ps.files
                .iter()
                .find(|f| f.key == key)
                .and_then(|f| f.summary.as_ref().ok())
                .map(|s| s.state.seeded())
                .unwrap_or_default()
        };
        let crashed = ps.checkpoints.as_ref().map(|c| c.crashed());
        let mut checks: Vec<(String, bool)> = Vec::new();
        checks.push((format!("{} marker hit(s) of {}", r.hits.iter().filter(|h| expected.paths.contains(&h.path)).count(), n), r.all_hit()));
        match exit {
            SessionExit::Clean | SessionExit::CloseAfter(_) => {
                // SR-O1: a launch killed after a complete final write counts as clean (SR-C1).
                checks.push((
                    format!("exit 0, or CLEAN-THEN-KILLED ({})", r.end_label()),
                    r.clean_exit_ok(),
                ));
                checks.push((
                    "sessionstore.jsonlz4 written after the launch, holding every URL".to_string(),
                    r.clean_written && expected.paths.is_subset(&file_seeded("clean")),
                ));
                checks.push((
                    "sessionCheckpoints.json: clean exit (final-state-write-complete)".to_string(),
                    crashed == Some(false),
                ));
            }
            SessionExit::KillAfterWrite => {
                checks.push((
                    "recovery.jsonlz4 written after the launch, holding every URL".to_string(),
                    r.recovery_ms.is_some() && expected.paths.is_subset(&file_seeded("recovery")),
                ));
                checks.push(("no sessionstore.jsonlz4".to_string(), !profile.join("sessionstore.jsonlz4").exists()));
                checks.push((
                    "sessionCheckpoints.json: crash (no final-state-write-complete)".to_string(),
                    crashed == Some(true),
                ));
            }
            SessionExit::Wait(_) => {}
        }
        checks.push(("no process left from the tree".to_string(), r.leftover.is_empty()));
        let mut c = String::from("  checks:\n");
        for (what, ok) in &checks {
            let _ = writeln!(c, "    [{}] {what}", if *ok { "ok" } else { "FAIL" });
            pass &= ok;
        }
        log(c);
        if prefs_fact.is_none() && profile.join("prefs.js").exists() {
            let (inp, missing) = user_js_in_prefs(&profile);
            prefs_fact = Some(format!(
                "user.js -> prefs.js (after launch {}): {} of {} SESSION_USER_JS prefs in prefs.js{}\n",
                i + 1,
                inp.len(),
                inp.len() + missing.len(),
                if missing.is_empty() { String::new() } else { format!(" (missing: {})", missing.join(", ")) }
            ));
            log(format!("  {}", prefs_fact.as_deref().unwrap_or("")));
        }
        log(ps.report(&expected).lines().map(|l| format!("  {l}\n")).collect());
    }
    log(format!("\nSession launches: {}\n", if pass { "PASS" } else { "FAIL" }));
    let summary = dir.join("session-launch.txt");
    fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
    println!("Wrote {}", summary.display());
    Ok(if pass { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE })
}

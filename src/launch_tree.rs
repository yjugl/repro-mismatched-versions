//! SR-O7: a launch's processes, followed across a Firefox restart, and the
//! startup-crash bookkeeping that decides an automatic Troubleshoot Mode
//! restart.
//!
//! A start that finds `toolkit.startup.recent_crashes` above
//! `toolkit.startup.max_resumed_crashes` (3) restarts itself into safe mode
//! from `nsXREDirProvider::DoStartup` (`RestartInSafeMode(eForceQuit)`),
//! before the profile is used. The restart (`LaunchChild` ->
//! `WinLaunchChild`, 157.0b1) is a `CreateProcessW` of the same image by the
//! browser process, **without inherited handles** (so its stdout is not the
//! launch's console file) and with `MOZ_LAUNCHER_PROCESS=1`, which makes the
//! new `firefox.exe` a launcher again: it starts a browser process and exits
//! (the restart arguments lost `--wait-for-browser`, the first launcher
//! removed it). Chain: harness -> launcher -> browser -> launcher' ->
//! browser'. The first browser exits once the restart has its message queue,
//! the first launcher then returns its exit code (0) to the harness, and
//! browser' (the Troubleshoot Mode prompt) is no descendant of a live
//! process of the launch any more.
//!
//! `LaunchTree` adopts every `firefox.exe` of the launch's install image
//! created after the launch that is not a child process (`-contentproc`), not
//! a background task (`--backgroundtask`) and not the launcher's own browser
//! (parent = the launched process): those are restart processes; their
//! descendants are searched for windows and message boxes, the launch is
//! followed until they exit, and the harness kills them with the tree.
//! `CrashTracking` reads, before the launch, what `nsAppStartup::
//! TrackStartupCrashBegin` will read (`prefs.js`, `parent.lock`'s mtime) and
//! predicts the restart.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use crate::session::{self, PrefsFile};
use crate::session_launch::{TroubleshootPrompt, TROUBLESHOOT_TITLE};
use crate::updater;

/// FILETIME ticks (100 ns) between 1601-01-01 and the Unix epoch.
const FILETIME_UNIX: u64 = 116_444_736_000_000_000;

fn filetime(t: SystemTime) -> u64 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    FILETIME_UNIX + d.as_secs() * 10_000_000 + u64::from(d.subsec_nanos()) / 100
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(handle: HANDLE, class: u32, info: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
}

/// `ProcessCommandLineInformation` (Windows 8.1+): a `UNICODE_STRING`
/// followed by its buffer.
const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

/// The command line of the process behind `h` (`PROCESS_QUERY_LIMITED_INFORMATION`).
fn command_line(h: HANDLE) -> Option<String> {
    let mut buf = vec![0u64; 8192];
    let mut ret = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            h,
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut ret,
        )
    };
    if status < 0 {
        return None;
    }
    let us = unsafe { &*(buf.as_ptr() as *const UnicodeString) };
    if us.buffer.is_null() {
        return None;
    }
    let chars = unsafe { std::slice::from_raw_parts(us.buffer, us.length as usize / 2) };
    Some(String::from_utf16_lossy(chars))
}

/// SR-O12: the command line of process `pid` (`None` if it cannot be opened or read).
pub(crate) fn command_line_of(pid: u32) -> Option<String> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let c = command_line(h);
    unsafe { CloseHandle(h) };
    c
}

fn image_path(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn creation_time(h: HANDLE) -> Option<u64> {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
    if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) } == 0 {
        return None;
    }
    Some((u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime))
}

/// One restart process: a `firefox.exe` of the launch outside the launched
/// process's own launcher -> browser pair (module doc).
pub struct RestartProc {
    pub pid: u32,
    pub ppid: u32,
    /// First seen, ms from the launch.
    pub seen_ms: u64,
    pub cmdline: Option<String>,
    /// Exit code and when the exit was seen (ms); `None` = running, or killed
    /// by the harness (`killed`).
    pub exit: Option<(i32, u64)>,
    pub killed: bool,
    handle: HANDLE,
}

impl RestartProc {
    fn alive(&self) -> bool {
        self.exit.is_none() && !self.killed
    }
}

/// The processes of one launch (module doc).
pub struct LaunchTree {
    root: u32,
    /// Lowercased install dir with a trailing `\`.
    prefix: String,
    /// The launch's start as FILETIME ticks, less 1 s.
    since: u64,
    /// `firefox.exe` pids already examined.
    checked: BTreeSet<u32>,
    pub restarts: Vec<RestartProc>,
    /// Background tasks seen (`firefox.exe --backgroundtask ...`), not followed.
    pub background_tasks: Vec<String>,
}

impl LaunchTree {
    pub fn new(root: u32, install: &Path, start: SystemTime) -> LaunchTree {
        // SR-O15: absolute, as the image paths are (`--relaunch work/<run>` is relative).
        let install = std::path::absolute(install).unwrap_or_else(|_| install.to_path_buf());
        let mut prefix = install.to_string_lossy().replace('/', "\\").to_lowercase();
        if !prefix.ends_with('\\') {
            prefix.push('\\');
        }
        LaunchTree {
            root,
            prefix,
            since: filetime(start).saturating_sub(10_000_000),
            checked: BTreeSet::new(),
            restarts: Vec::new(),
            background_tasks: Vec::new(),
        }
    }

    /// One poll at `ms`: adopt new restart processes, note their exits, and
    /// return the pids whose windows belong to the launch (the launched
    /// process's tree and every live restart process's tree).
    pub fn poll(&mut self, ms: u64) -> Vec<u32> {
        let entries = updater::process_entries();
        for (pid, ppid, name) in &entries {
            if *pid == self.root || !name.eq_ignore_ascii_case("firefox.exe") || !self.checked.insert(*pid) {
                continue;
            }
            let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, *pid) };
            if h.is_null() {
                continue;
            }
            let ours = image_path(h).is_some_and(|p| p.to_lowercase().starts_with(&self.prefix))
                && creation_time(h).is_some_and(|c| c >= self.since);
            let cmdline = if ours { command_line(h) } else { None };
            let lc = cmdline.as_deref().map(str::to_lowercase).unwrap_or_default();
            if !ours || lc.contains(" -contentproc") || *ppid == self.root {
                unsafe { CloseHandle(h) };
                continue;
            }
            if lc.contains("-backgroundtask") {
                self.background_tasks.push(format!("pid {pid}: {}", cmdline.as_deref().unwrap_or("").trim()));
                unsafe { CloseHandle(h) };
                continue;
            }
            self.restarts.push(RestartProc { pid: *pid, ppid: *ppid, seen_ms: ms, cmdline, exit: None, killed: false, handle: h });
        }
        for r in self.restarts.iter_mut().filter(|r| r.alive()) {
            if unsafe { WaitForSingleObject(r.handle, 0) } == WAIT_OBJECT_0 {
                let mut code = 0u32;
                let c = if unsafe { GetExitCodeProcess(r.handle, &mut code) } != 0 { code as i32 } else { -1 };
                r.exit = Some((c, ms));
            }
        }
        let mut roots = vec![self.root];
        roots.extend(self.restarts.iter().filter(|r| r.alive()).map(|r| r.pid));
        updater::tree_of(&entries, &roots)
    }

    /// SR-O12: never adopt `pid` as a restart process (an adopted launch's
    /// own launcher, still running when the tree is built).
    pub fn ignore(&mut self, pid: u32) {
        self.checked.insert(pid);
    }

    /// A restart process is still running.
    pub fn alive(&self) -> bool {
        self.restarts.iter().any(RestartProc::alive)
    }

    /// The launch restarted (a restart process was seen).
    pub fn restarted(&self) -> bool {
        !self.restarts.is_empty()
    }

    /// The process the launch was followed to: the last restart process.
    pub fn followed(&self) -> Option<&RestartProc> {
        self.restarts.last()
    }

    /// Kill every live restart process with its descendants (`updater::kill_tree`).
    pub fn kill(&mut self) {
        for r in self.restarts.iter_mut().filter(|r| r.alive()) {
            updater::kill_tree(r.pid);
            r.killed = true;
        }
    }

    /// Report lines (empty without a restart).
    pub fn render(&self, launcher_exit: Option<(Option<i32>, u64)>) -> String {
        let mut s = String::new();
        if self.restarts.is_empty() {
            return s;
        }
        let first = match launcher_exit {
            Some((Some(c), ms)) => format!("the launched process exited {c} at {ms} ms"),
            Some((None, ms)) => format!("the launched process ended at {ms} ms (exit code unknown)"),
            None => "the launched process was still running when the launch ended".to_string(),
        };
        let _ = writeln!(
            s,
            "  RESTARTED (SR-O7): {} restart process(es) outside the launched process's tree; {first}; \
the launch was followed to the last one (its stdout is not the console file: no inherited handles)",
            self.restarts.len()
        );
        for r in &self.restarts {
            let end = match (r.exit, r.killed) {
                (Some((c, ms)), _) => format!("exit {c} at {ms} ms"),
                (None, true) => "killed by the harness".to_string(),
                (None, false) => "still running at the end (reaped with the install's processes)".to_string(),
            };
            let cmd = r.cmdline.as_deref().map_or("(command line unreadable)".to_string(), |c| c.trim().to_string());
            let _ = writeln!(s, "    pid {} (parent pid {}), seen at {} ms, {end}: {cmd}", r.pid, r.ppid, r.seen_ms);
        }
        if !self.background_tasks.is_empty() {
            let _ = writeln!(s, "    background tasks (not followed): {}", self.background_tasks.join("; "));
        }
        s
    }
}

impl Drop for LaunchTree {
    fn drop(&mut self) {
        for r in &self.restarts {
            unsafe { CloseHandle(r.handle) };
        }
    }
}

// ---------------------------------------------------------------------------
// Startup-crash bookkeeping (prediction)

pub const PREF_LAST_SUCCESS: &str = "toolkit.startup.last_success";
pub const PREF_RECENT_CRASHES: &str = "toolkit.startup.recent_crashes";
pub const PREF_MAX_RESUMED: &str = "toolkit.startup.max_resumed_crashes";
/// `browser/app/profile/firefox.js` (140-157).
pub const DEFAULT_MAX_RESUMED: i64 = 3;
/// `TrackStartupCrashBegin`'s `MAX_STARTUP_BUFFER` (s) and `MAX_TIME_SINCE_STARTUP` (6 h, ms).
const STARTUP_BUFFER_S: i64 = 10;
const MAX_SINCE_STARTUP_S: i64 = 6 * 3600;

/// What `nsAppStartup::TrackStartupCrashBegin` (157.0b1, unchanged 140-157)
/// will read at the next start of `profile`: `prefs.js` and the mtime of
/// `parent.lock` (on Windows never deleted: the previous start's lock).
#[derive(Clone, Debug, Default)]
pub struct CrashTracking {
    pub last_success: Option<i64>,
    pub recent_crashes: Option<i64>,
    /// `max_resumed_crashes` from `prefs.js`, else the default.
    pub max_resumed: i64,
    pub max_resumed_in_prefs: bool,
    /// `parent.lock` mtime, s since the epoch.
    pub lock_s: Option<i64>,
    pub now_s: i64,
    /// `MOZ_DISABLE_AUTO_SAFE_MODE` / `XRE_PROFILE_PATH` in the harness's environment.
    pub env: Vec<String>,
}

/// The prediction: the start counts a crash, and the restart into automatic
/// Troubleshoot Mode.
pub struct CrashPrediction {
    pub counts_crash: bool,
    /// `recent_crashes` after the check.
    pub recent_after: i64,
    pub restart: bool,
    pub why: String,
}

impl CrashTracking {
    pub fn read(profile: &Path) -> CrashTracking {
        let prefs = PrefsFile::read(&profile.join("prefs.js"));
        let int = |n: &str| prefs.raw(n).and_then(|v| v.trim().parse::<i64>().ok());
        let max = int(PREF_MAX_RESUMED);
        let lock_s = std::fs::metadata(profile.join("parent.lock"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let env = ["MOZ_DISABLE_AUTO_SAFE_MODE", "XRE_PROFILE_PATH"]
            .iter()
            .filter(|v| std::env::var_os(v).is_some())
            .map(|v| v.to_string())
            .collect();
        CrashTracking {
            last_success: int(PREF_LAST_SUCCESS),
            recent_crashes: int(PREF_RECENT_CRASHES),
            max_resumed: max.unwrap_or(DEFAULT_MAX_RESUMED),
            max_resumed_in_prefs: max.is_some(),
            lock_s,
            now_s: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64),
            env,
        }
    }

    pub fn predict(&self) -> CrashPrediction {
        let r = self.recent_crashes.unwrap_or(0);
        let m = self.max_resumed;
        let over = |n: i64| m != -1 && n > m;
        let none = |why: String| CrashPrediction { counts_crash: false, recent_after: 0, restart: false, why };
        if self.env.iter().any(|e| e == "MOZ_DISABLE_AUTO_SAFE_MODE") {
            return none("MOZ_DISABLE_AUTO_SAFE_MODE set: never".to_string());
        }
        let Some(s) = self.last_success else {
            return none(format!("no {PREF_LAST_SUCCESS}: tracking off, recent_crashes cleared"));
        };
        let Some(lock) = self.lock_s else {
            return none("no parent.lock (no previous start in this directory): recent_crashes cleared".to_string());
        };
        if self.env.iter().any(|e| e == "XRE_PROFILE_PATH") {
            return CrashPrediction {
                counts_crash: false,
                recent_after: r,
                restart: over(r),
                why: "XRE_PROFILE_PATH set: the lock is not checked".to_string(),
            };
        }
        let d = lock - s;
        if d.abs() <= STARTUP_BUFFER_S {
            return CrashPrediction {
                counts_crash: false,
                recent_after: r,
                restart: over(r),
                why: format!("parent.lock {d:+} s from last_success (within {STARTUP_BUFFER_S} s): the last start succeeded"),
            };
        }
        if self.now_s <= s {
            return none("last_success in the future: check fails".to_string());
        }
        if lock >= self.now_s - MAX_SINCE_STARTUP_S {
            let n = r + 1;
            return CrashPrediction {
                counts_crash: true,
                recent_after: n,
                restart: over(n),
                why: format!("parent.lock {d:+} s from last_success, within 6 h: the last start counts as a startup crash"),
            };
        }
        none(format!("parent.lock {d:+} s from last_success, older than 6 h: recent_crashes cleared"))
    }

    /// One report line.
    pub fn render(&self) -> String {
        let p = self.predict();
        let ts = |v: Option<i64>| v.map_or("(unset)".to_string(), |s| format!("{s} ({})", session::fmt_ms(s * 1000)));
        let verdict = if p.restart {
            format!(
                "recent_crashes {} > max_resumed_crashes {}: automatic Troubleshoot Mode restart PREDICTED",
                p.recent_after, self.max_resumed
            )
        } else if p.counts_crash {
            format!("recent_crashes {} (max_resumed_crashes {}): a normal start", p.recent_after, self.max_resumed)
        } else {
            "a normal start".to_string()
        };
        format!(
            "startup-crash tracking before the launch (SR-O7): {PREF_LAST_SUCCESS} {}, {PREF_RECENT_CRASHES} {}, \
max_resumed_crashes {}{}, parent.lock mtime {}{}; {}: {verdict}",
            ts(self.last_success),
            self.recent_crashes.map_or("(unset)".to_string(), |v| v.to_string()),
            self.max_resumed,
            if self.max_resumed_in_prefs { " (prefs.js)" } else { " (default)" },
            ts(self.lock_s),
            if self.env.is_empty() { String::new() } else { format!(", env {}", self.env.join(" ")) },
            p.why
        )
    }
}

// ---------------------------------------------------------------------------
// SR-O15: the restart followed in the other launch paths

/// `--startup-crashes <N>` (SR-O15): before each launch `Follow` drives
/// (`relaunch_on_profile_ui`, `verify_startup`, the SR-D2 stray), the
/// profile's startup-crash bookkeeping is planted (`plant_startup_crashes`).
/// -1 = off.
static STARTUP_CRASHES: AtomicI64 = AtomicI64::new(-1);

pub fn set_startup_crashes(n: Option<i64>) {
    STARTUP_CRASHES.store(n.unwrap_or(-1), Ordering::Relaxed);
}

/// `last_success` planted this long before the launch (s).
const PLANT_LAST_SUCCESS_AGO_S: u64 = 3600;
/// `parent.lock` mtime planted this long before the launch (s).
const PLANT_LOCK_AGO_S: u64 = 60;

/// SR-O15 `--startup-crashes <N>`: make `profile` look as if its previous
/// start crashed after `n` counted startup crashes: `prefs.js` gets
/// `toolkit.startup.recent_crashes = n` and `toolkit.startup.last_success` =
/// 1 h ago, `parent.lock` (created if missing, the previous start's lock on
/// Windows) gets an mtime 60 s ago. `TrackStartupCrashBegin` then counts one
/// more crash (lock > 10 s from `last_success`, within 6 h): `n + 1`, an
/// automatic Troubleshoot Mode restart when that exceeds
/// `max_resumed_crashes` (3), i.e. from `n` = 3 (`CrashTracking::predict`
/// says it). Firefox must not be running on the profile. The record line.
pub fn plant_startup_crashes(profile: &Path, n: i64) -> Result<String, String> {
    let now = SystemTime::now();
    let now_s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let last = now_s.saturating_sub(PLANT_LAST_SUCCESS_AGO_S);
    std::fs::create_dir_all(profile).map_err(|e| format!("create {}: {e}", profile.display()))?;
    let prefs = profile.join("prefs.js");
    crate::session_seq::set_pref_line(&prefs, PREF_RECENT_CRASHES, Some(&n.to_string()))?;
    crate::session_seq::set_pref_line(&prefs, PREF_LAST_SUCCESS, Some(&last.to_string()))?;
    let lock = profile.join("parent.lock");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .map_err(|e| format!("open {}: {e}", lock.display()))?;
    f.set_modified(now - Duration::from_secs(PLANT_LOCK_AGO_S))
        .map_err(|e| format!("set the mtime of {}: {e}", lock.display()))?;
    Ok(format!(
        "--startup-crashes {n} (SR-O15): planted {PREF_RECENT_CRASHES} = {n}, {PREF_LAST_SUCCESS} = {last} \
({PLANT_LAST_SUCCESS_AGO_S} s ago), parent.lock mtime {PLANT_LOCK_AGO_S} s ago (the previous start crashed)"
    ))
}

/// How long a headless launch is followed once its predicted Troubleshoot
/// Mode restart is seen: the prompt is a modal window of a headless process
/// (no HWND to close), so it would wait until the launch's timeout (SR-O7
/// `k1`); the launch is ended (killed) this long after the restart instead.
pub const HEADLESS_PROMPT_GRACE: Duration = Duration::from_secs(5);

/// SR-O15: a launch outside `session_launch` followed across a Troubleshoot
/// Mode restart (SR-O7): its `LaunchTree`, the startup-crash prediction read
/// before the spawn, and the prompt (visible: recorded through UI
/// Automation and closed = quit; headless: invisible, the launch ended
/// `HEADLESS_PROMPT_GRACE` after the predicted restart). The caller polls
/// it, reports its launched process's exit (`root_exited`), stops at
/// `done()` (or kills with `kill()`), then takes the record (`finish`).
pub struct Follow {
    tree: LaunchTree,
    crash_tracking: CrashTracking,
    planted: Option<Result<String, String>>,
    visible: bool,
    start: Instant,
    launcher_exit: Option<(Option<i32>, u64)>,
    prompt: Option<TroubleshootPrompt>,
    prompt_closed_at: Option<Instant>,
    first_restart_at: Option<Instant>,
    headless_ended: bool,
}

/// What `Follow::prepare` did before the spawn.
pub struct FollowPre {
    planted: Option<Result<String, String>>,
    crash_tracking: CrashTracking,
}

impl Follow {
    /// Before the spawn: `--startup-crashes` planted, then what the start's
    /// startup-crash check will read.
    pub fn prepare(profile: &Path) -> FollowPre {
        let n = STARTUP_CRASHES.load(Ordering::Relaxed);
        let planted = (n >= 0).then(|| plant_startup_crashes(profile, n));
        FollowPre { planted, crash_tracking: CrashTracking::read(profile) }
    }

    /// Right after the spawn of `root` from `install` at `start` / `start_sys`.
    pub fn new(pre: FollowPre, root: u32, install: &Path, start: Instant, start_sys: SystemTime, visible: bool) -> Follow {
        Follow {
            tree: LaunchTree::new(root, install, start_sys),
            crash_tracking: pre.crash_tracking,
            planted: pre.planted,
            visible,
            start,
            launcher_exit: None,
            prompt: None,
            prompt_closed_at: None,
            first_restart_at: None,
            headless_ended: false,
        }
    }

    fn ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// One poll: restart processes adopted, the Troubleshoot Mode prompt
    /// recorded and closed (visible). The launch's pids (the launched
    /// process's tree and every live restart process's).
    pub fn poll(&mut self) -> Vec<u32> {
        let pids = self.tree.poll(self.ms());
        if self.first_restart_at.is_none() && self.tree.restarted() {
            self.first_restart_at = Some(Instant::now());
        }
        if self.visible {
            for (hwnd, class, title) in updater::find_moz_windows_in(pids.clone()) {
                if !title.contains(TROUBLESHOOT_TITLE) {
                    continue;
                }
                if self.prompt.is_none() {
                    let seen_ms = self.ms();
                    let text = updater::uia_text(hwnd, Duration::from_secs(10));
                    self.prompt = Some(TroubleshootPrompt {
                        window: format!("{class}: {title}"),
                        text,
                        seen_ms,
                        in_restart: self.tree.restarted(),
                        closes: 0,
                        continued: false,
                    });
                }
                if self.prompt_closed_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
                    updater::close_dialog(hwnd);
                    if let Some(p) = self.prompt.as_mut() {
                        p.closes += 1;
                    }
                    self.prompt_closed_at = Some(Instant::now());
                }
            }
        }
        pids
    }

    /// The launched process exited (`code`, `None` = unknown). Once.
    pub fn root_exited(&mut self, code: Option<i32>) {
        if self.launcher_exit.is_none() {
            self.launcher_exit = Some((code, self.ms()));
            // One more look: the restart process, if any, is up by now.
            self.poll();
        }
    }

    pub fn root_has_exited(&self) -> bool {
        self.launcher_exit.is_some()
    }

    /// The launch is over by itself: the launched process exited and no
    /// restart process is alive.
    pub fn done(&self) -> bool {
        self.launcher_exit.is_some() && !self.tree.alive()
    }

    /// The exit code the launch ended with: the followed restart process's,
    /// else the launched process's.
    pub fn exit_code(&self) -> Option<i32> {
        match self.tree.followed() {
            Some(r) => r.exit.map(|e| e.0),
            None => self.launcher_exit.and_then(|e| e.0),
        }
    }

    /// Headless: the predicted restart has been followed `HEADLESS_PROMPT_GRACE`
    /// and is still running (its invisible prompt waits): end the launch
    /// (`end_headless_prompt`).
    pub fn headless_prompt_wait(&self) -> bool {
        !self.visible
            && self.tree.alive()
            && self.crash_tracking.predict().restart
            && self.first_restart_at.is_some_and(|t| t.elapsed() >= HEADLESS_PROMPT_GRACE)
    }

    /// End a headless launch at its invisible prompt: the restart processes
    /// are killed (the caller kills its own tree).
    pub fn end_headless_prompt(&mut self) {
        self.headless_ended = true;
        self.tree.kill();
    }

    /// Kill every live restart process (the caller kills the launched tree).
    pub fn kill(&mut self) {
        self.tree.kill();
    }

    /// The Troubleshoot Mode prompt was seen (visible).
    pub fn prompt_seen(&self) -> bool {
        self.prompt.is_some()
    }

    /// The record (the tree's handles are closed). `ended_before`: the start
    /// ended before the startup-crash check (the downgrade lockout, a
    /// NO-START message box).
    pub fn finish(self, ended_before: bool) -> FollowRecord {
        let restarted = self.tree.restarted();
        let restart_render = self.tree.render(self.launcher_exit);
        FollowRecord {
            crash_tracking: self.crash_tracking,
            planted: self.planted,
            visible: self.visible,
            restarted,
            restart_render,
            prompt: self.prompt,
            headless_ended: self.headless_ended,
            ended_before,
        }
    }
}

/// `Follow`'s record (SR-O15).
#[derive(Clone, Debug)]
pub struct FollowRecord {
    pub crash_tracking: CrashTracking,
    /// `--startup-crashes`: the planting line, or why it failed.
    pub planted: Option<Result<String, String>>,
    pub visible: bool,
    pub restarted: bool,
    /// `LaunchTree::render` (empty without a restart).
    pub restart_render: String,
    pub prompt: Option<TroubleshootPrompt>,
    /// Headless: ended `HEADLESS_PROMPT_GRACE` after the predicted restart.
    pub headless_ended: bool,
    /// The start ended before the startup-crash check (`Follow::finish`).
    pub ended_before: bool,
}

impl FollowRecord {
    /// `TROUBLESHOOT` (as `SessionLaunch::troubleshoot`): the Troubleshoot
    /// Mode prompt seen (and closed = quit), or, headless, a restart where
    /// the startup-crash tracking predicted it. The detail.
    pub fn troubleshoot(&self) -> Option<String> {
        let p = self.crash_tracking.predict();
        let closed = |t: &TroubleshootPrompt| if t.closes > 0 { "closed = quit" } else { "not closed" };
        match &self.prompt {
            Some(t) if t.automatic() => Some(format!(
                "automatic Troubleshoot Mode{}, recent_crashes {}; prompt {}",
                if self.restarted { " restart" } else { "" },
                p.recent_after,
                closed(t)
            )),
            Some(t) => Some(format!("requested Troubleshoot Mode prompt; {}", closed(t))),
            None if !self.visible && self.restarted && p.restart => Some(format!(
                "automatic Troubleshoot Mode restart (headless: prompt not visible{}), recent_crashes {}",
                if self.headless_ended {
                    format!(", launch ended {} s after the restart", HEADLESS_PROMPT_GRACE.as_secs())
                } else {
                    String::new()
                },
                p.recent_after
            )),
            None => None,
        }
    }

    /// Worth reporting: planted, restarted, a restart predicted, or a prompt.
    pub fn notable(&self) -> bool {
        self.planted.is_some() || self.restarted || self.prompt.is_some() || self.crash_tracking.predict().restart
    }

    /// Report lines, each indented by two spaces.
    pub fn render(&self) -> String {
        let mut s = String::new();
        match &self.planted {
            Some(Ok(l)) => {
                let _ = writeln!(s, "  {l}");
            }
            Some(Err(e)) => {
                let _ = writeln!(s, "  --startup-crashes (SR-O15): planting FAILED: {e}");
            }
            None => {}
        }
        let predicted = self.crash_tracking.predict().restart;
        let observed = if self.restarted { "a restart" } else { "no restart" };
        let note = match (predicted, self.restarted) {
            (true, false) if self.ended_before => " (the start ended before the startup-crash check: lockout / message box)",
            (p, r) if p != r => " (MISMATCH)",
            _ => "",
        };
        let _ = writeln!(s, "  {}; observed: {observed}{note}", self.crash_tracking.render());
        s.push_str(&self.restart_render);
        if let Some(t) = &self.prompt {
            let _ = writeln!(s, "  {}", t.render());
        }
        if let Some(t) = self.troubleshoot() {
            let _ = writeln!(s, "  TROUBLESHOOT (SR-O15): {t}");
        }
        s
    }
}

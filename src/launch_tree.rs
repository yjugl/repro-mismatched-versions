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
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use crate::session::{self, PrefsFile};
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
        let mut prefix = install.to_string_lossy().to_lowercase();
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

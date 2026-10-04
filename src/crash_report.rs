//! SR-O22: no harness-launched Firefox crash reaches Mozilla.
//!
//! A main-process crash makes Firefox's exception handler start
//! `crashreporter.exe <dump>` (`nsExceptionHandler.cpp` `LaunchProgram`,
//! `CreateProcess` with the crashing process's environment). The Rust client
//! (`toolkit/crashreporter/client/app`) moves the dump and its `.extra` to
//! `%APPDATA%\Mozilla\Firefox\Crash Reports\pending\` (the developer's real
//! data directory: Firefox sets `MOZ_CRASHREPORTER_DATA_DIRECTORY` itself
//! from `UAppData`, no `--profile` changes it), then, first thing in
//! `ReportCrash::run`, submits its Glean `crash` ping (`send_crash_ping`)
//! from a Glean store in `Crash Reports\glean\` shared with the developer's
//! own crashes. That Glean is configured only from the crashed profile's
//! `prefs.js` (`glean.rs`: `datareporting.healthreport.uploadEnabled`,
//! `toolkit.telemetry.server`; no `prefs.js` = upload on): neither `user.js`
//! nor SR-O21's `telemetry.fog.test.localhost_port` is read. Its uploader
//! sends through a `firefox.exe --backgroundtask crashreporterNetworkBackend`,
//! else `curl.exe`. Firefox's `CrashManager` also runs `crashreporter.exe
//! --send-ping` (child crashes, crash events found at startup) and
//! `--ping-cleanup` (uploads the shared store's pending pings), both with
//! the same Glean. The crash *report* (minidump) is only submitted from the
//! client's UI (Restart / Quit with "Tell Mozilla" checked; the harness
//! kills the client first) or later, from any Firefox's unsubmitted-crash
//! notification over `pending\` (`CrashSubmit.sys.mjs`).
//!
//! So, by default (`apply_env`, before any child process):
//! - `MOZ_AUTOMATION=1` in the harness's environment, inherited by every
//!   Firefox, the updater (and its callback), every `crashreporter.exe`: the
//!   client's Glean (148+: the `crashping` crate, bug 1989439, checks it
//!   next to `XPCSHELL_TEST_PROFILE_DIR`; bug 2033104 only added
//!   `MOZ_DISABLE_NONLOCAL_CONNECTIONS` in 152, SR-O23) then drops its
//!   uploader and its server (`crashping/src/lib.rs` `init_with_no_lock`,
//!   the test-harness switch), so Glean's default `HttpUploader` answers 200
//!   without any request (`glean/src/net/http_uploader.rs`) and the ping is
//!   deleted. In Firefox (release build) the variable
//!   only makes the launcher wait for the browser (as `--headless` /
//!   `--wait-for-browser`, which nearly every harness launch has anyway),
//!   skips ASRouter's `skip_in_tests` messages (OS prompts, infobars) and
//!   tags FOG's pings `automation` without the metrics-ping scheduler. Not
//!   `MOZ_DISABLE_NONLOCAL_CONNECTIONS`, which the client honours too: in
//!   Firefox it refuses every non-local connection and an HTTP channel
//!   refused that way crashes (`nsHttpChannel::OnStartRequest`,
//!   "Attempting to connect to non-local address!": a 157.0b1 seed crashed
//!   1 s in, on `location.services.mozilla.com`). Not set with
//!   `--crash-upload`.
//! - `MOZ_CRASHREPORTER_URL` = a dead loopback URL: the report submission of
//!   the client (`config.rs`, before the `.extra`'s `ServerURL`) and of
//!   Firefox's `CrashSubmit` fail locally. Not set with `--crash-upload`.
//! - SR-O23, **an isolated user data directory**: `USERPROFILE`, `APPDATA`
//!   and `LOCALAPPDATA` point into `work\crash-home\`. Firefox finds its
//!   `UAppData` with `SHGetKnownFolderPath(FOLDERID_RoamingAppData,
//!   KF_FLAG_DONT_VERIFY)` (`nsXREDirProvider.cpp` `GetShellFolderPath`),
//!   which expands the `User Shell Folders` value
//!   `%USERPROFILE%\AppData\Roaming` with the process's environment. There
//!   is no other lever on Windows: Firefox overwrites
//!   `MOZ_CRASHREPORTER_DATA_DIRECTORY` itself, and `CrashManager` passes
//!   `UAppData\Crash Reports` to `--send-ping` / `--ping-cleanup` as an
//!   argument, with no pref to turn either off (`_disableGleanPing` is for
//!   its test subclass). So every harness `crashreporter.exe` (crash client,
//!   `--send-ping`, `--ping-cleanup` 57 s after startup) works on
//!   `work\crash-home\AppData\Roaming\Mozilla\Firefox\Crash Reports\`
//!   (`glean\`, `pending\`, `submit.log`), never on the developer's: with
//!   `MOZ_AUTOMATION` a cleanup fakes the upload of every pending ping of
//!   the store it opens, so on the shared store it would discard the
//!   developer's own unsent crash pings. `check_redirect` first: the
//!   registry value must start with `%USERPROFILE%` (a redirected AppData
//!   would defeat it; the harness then refuses to run without
//!   `--crash-upload`). With `--profile` under `work\` nothing else
//!   changes: the profile's local directory stays the profile itself (under
//!   neither profiles root), the update root is in `%ProgramData%`,
//!   `profiles.ini` / `installs.ini` are only read (the fake ones are
//!   absent, the harness profiles are in neither). The harness's own
//!   PowerShell children get the real values back (`host_env`).
//! - SR-O23, `CURL_HOME` = `work\crash-home\` with a `.curlrc` / `_curlrc`
//!   naming a dead proxy (`127.0.0.1:9`, `noproxy ""` over any `NO_PROXY`):
//!   the ESR 140 client has no test switch (its Glean always keeps its
//!   uploader) and uploads with the `curl` executable (`net/http.rs`), so
//!   its crash ping fails to connect, a recoverable failure: kept pending in
//!   the isolated store, which no real Firefox reads. Firefox reads no
//!   `CURL_HOME`. 141-147 clients upload through `firefox.exe
//!   --backgroundtask crashreporterNetworkBackend` (Necko, no environment
//!   lever on Windows) before curl and have no `MOZ_AUTOMATION` check: the
//!   harness refuses those trees without `--crash-upload` (`check_trees`;
//!   SR-O24 `check_install`: the tree of every launch, by its own version).
//! - after a teardown that found a crash client (`contain_pending`, from
//!   `updater::kill_firefox_in`) and with `--cleanup`: the harness's crash
//!   reports are moved out of `pending\` (the isolated one: all of them;
//!   the real one, reports from before SR-O23: `.extra` `ProfileDirectory`
//!   under `work\`, or a profile whose `user.js` has SR-O21's pref) into
//!   `work\crash-reports\` (`index.txt`), so no Firefox (a later harness
//!   launch's unsubmitted-crash notification included) offers to submit
//!   them. Not with `--crash-upload`.
//! - SR-O23: `client_kind` tells a crash client (`crashreporter.exe <dump>`)
//!   from `CrashManager`'s helpers (`--ping-cleanup`, `--send-ping`,
//!   `--analyze`): only the first is a crash.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const AUTOMATION_ENV: &str = "MOZ_AUTOMATION";
pub const REPORT_URL_ENV: &str = "MOZ_CRASHREPORTER_URL";
/// Port 9 (discard): nothing listens there on the host, the connection is
/// refused at once.
pub const DEAD_REPORT_URL: &str = "http://127.0.0.1:9/bug1681745-repro/no-crash-report-submission";

static CRASH_UPLOAD: AtomicBool = AtomicBool::new(false);

/// `--crash-upload`: real crash pings and report submission, reports left
/// in `pending\`.
pub fn set_crash_upload() {
    CRASH_UPLOAD.store(true, Ordering::SeqCst);
}

pub fn crash_upload() -> bool {
    CRASH_UPLOAD.load(Ordering::SeqCst)
}

/// SR-O23: the variables `apply_env` points into `work\crash-home\`.
const HOME_VARS: [&str; 3] = ["USERPROFILE", "APPDATA", "LOCALAPPDATA"];
pub const CURL_HOME_ENV: &str = "CURL_HOME";
/// `work\<HOME_DIR>`: the isolated user profile directory.
pub const HOME_DIR: &str = "crash-home";
/// The ESR 140 client's `curl` reads this from `CURL_HOME` (both names:
/// curl on Windows looks for `_curlrc` too).
const CURLRC: &str = "# SR-O23 (bug1681745-repro): crashreporter.exe's curl uploads go to a dead proxy.\n\
                      proxy = \"http://127.0.0.1:9\"\n\
                      noproxy = \"\"\n";

/// The developer's own values of `HOME_VARS` and `CURL_HOME`, taken before
/// `apply_env` replaces them.
static HOST_VARS: OnceLock<Vec<(&'static str, Option<OsString>)>> = OnceLock::new();
/// The isolated home, once `apply_env` set it.
static HOME: OnceLock<PathBuf> = OnceLock::new();

fn host_var(name: &str) -> Option<OsString> {
    match HOST_VARS.get() {
        Some(v) => v.iter().find(|(k, _)| *k == name).and_then(|(_, v)| v.clone()),
        None => std::env::var_os(name),
    }
}

/// The isolated home (`work\crash-home`), if the harness runs with it.
pub fn isolated_home() -> Option<&'static Path> {
    HOME.get().map(PathBuf::as_path)
}

/// `HKCU\...\Explorer\User Shell Folders` `AppData`, unexpanded.
fn shell_folder_raw(value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let key: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders".encode_utf16().chain([0]).collect();
    let name: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rv = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rv != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// SR-O23: `UAppData` follows `USERPROFILE` only if the roaming AppData
/// folder is registered as `%USERPROFILE%\...` (not redirected).
fn check_redirect() -> Result<(), String> {
    match shell_folder_raw("AppData") {
        Some(v) if v.to_ascii_uppercase().starts_with("%USERPROFILE%") => Ok(()),
        Some(v) => Err(format!(
            "the roaming AppData folder is registered as {v:?} (User Shell Folders), not under %USERPROFILE%: \
             the harness cannot give its Firefox launches their own user data directory, so a harness \
             crashreporter.exe would work on your real Crash Reports\\ (and discard your pending crash pings)"
        )),
        None => Err("cannot read HKCU User Shell Folders AppData: the harness cannot check that its Firefox launches get their own user data directory".to_string()),
    }
}

/// `work\crash-home\` with `AppData\Roaming`, `AppData\Local` and the curl
/// configuration.
fn prepare_home() -> Result<PathBuf, String> {
    let home = work_dir().ok_or("no current directory")?.join(HOME_DIR);
    for d in [home.join("AppData").join("Roaming"), home.join("AppData").join("Local")] {
        fs::create_dir_all(&d).map_err(|e| format!("create {}: {e}", d.display()))?;
    }
    for name in [".curlrc", "_curlrc"] {
        let f = home.join(name);
        if fs::read_to_string(&f).ok().as_deref() != Some(CURLRC) {
            fs::write(&f, CURLRC).map_err(|e| format!("write {}: {e}", f.display()))?;
        }
    }
    Ok(home)
}

/// Set the variables in the harness's own environment (called once from
/// `main`, after the arguments, before any thread or child process). An
/// error (no isolated home possible) stops the harness: run with
/// `--crash-upload` to accept the real crash-reporter behaviour.
pub fn apply_env() -> Result<(), String> {
    if crash_upload() {
        return Ok(());
    }
    let mut host: Vec<(&'static str, Option<OsString>)> = HOME_VARS.iter().map(|&k| (k, std::env::var_os(k))).collect();
    host.push((CURL_HOME_ENV, std::env::var_os(CURL_HOME_ENV)));
    let _ = HOST_VARS.set(host);
    check_redirect().map_err(|e| format!("SR-O23: {e}; pass --crash-upload to run with the real crash-reporter behaviour"))?;
    let home = prepare_home().map_err(|e| format!("SR-O23: isolated user data directory: {e}"))?;
    std::env::set_var(AUTOMATION_ENV, "1");
    std::env::set_var(REPORT_URL_ENV, DEAD_REPORT_URL);
    std::env::set_var("USERPROFILE", &home);
    std::env::set_var("APPDATA", home.join("AppData").join("Roaming"));
    std::env::set_var("LOCALAPPDATA", home.join("AppData").join("Local"));
    std::env::set_var(CURL_HOME_ENV, &home);
    let _ = HOME.set(home);
    Ok(())
}

/// SR-O23: give a non-Firefox child (the harness's PowerShell) the
/// developer's own user directories back.
pub fn host_env(cmd: &mut std::process::Command) {
    if isolated_home().is_none() {
        return;
    }
    for k in HOME_VARS.iter().copied().chain([CURL_HOME_ENV]) {
        match host_var(k) {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

/// True if a 148+ `crashreporter.exe`'s Glean fakes its uploads (the
/// client checks that the variable is present).
pub fn ping_faked() -> bool {
    std::env::var_os(AUTOMATION_ENV).is_some()
}

/// `Environment:` line field.
pub fn short() -> &'static str {
    match (ping_faked(), isolated_home().is_some()) {
        (true, true) => "faked, isolated",
        (true, false) => "faked",
        (false, _) => "REAL",
    }
}

/// `environment.txt` line.
pub fn text() -> String {
    let why = if crash_upload() { "--crash-upload" } else { "default" };
    let ping = if ping_faked() {
        format!(
            "faked, no request ({AUTOMATION_ENV}={}: a 148+ crashreporter.exe's Glean has no uploader; ESR 140's curl goes to a dead proxy, {CURL_HOME_ENV}; 141-147 trees refused)",
            std::env::var(AUTOMATION_ENV).unwrap_or_default()
        )
    } else {
        format!("REAL ({AUTOMATION_ENV} unset: crashreporter.exe uploads to Mozilla)")
    };
    let report = match std::env::var(REPORT_URL_ENV) {
        Ok(u) if u == DEAD_REPORT_URL => format!("to a dead loopback URL ({REPORT_URL_ENV})"),
        Ok(u) => format!("to {u} ({REPORT_URL_ENV}, inherited)"),
        Err(_) => "to the .extra's ServerURL (real)".to_string(),
    };
    let data = match isolated_home() {
        Some(h) => format!(
            "user data directory isolated in {} (USERPROFILE / APPDATA / LOCALAPPDATA: UAppData, Crash Reports\\ and its Glean store, the developer's never opened)",
            h.display()
        ),
        None => "the developer's real user data directory (Crash Reports\\ and its Glean store shared)".to_string(),
    };
    let moved = if crash_upload() { "left in pending\\" } else { "moved to work\\crash-reports\\" };
    format!("crash ping {ping}; report submission {report}; {data}; harness crash reports {moved} [{why}]")
}

/// SR-O23: refuse a tree whose `crashreporter.exe` none of the switches
/// reach (141-147: Necko background task first, no `MOZ_AUTOMATION` check).
/// `trees` = `(label, application.ini Version)`.
pub fn check_trees(trees: &[(&str, &str)]) -> Result<(), String> {
    if crash_upload() {
        return Ok(());
    }
    for (label, version) in trees {
        let major = crate::profile::major(version);
        if (141..=147).contains(&major) {
            return Err(format!(
                "SR-O23: {label} is {version}: a 141-147 crashreporter.exe uploads its crash ping through \
                 `firefox.exe --backgroundtask crashreporterNetworkBackend` (Necko) before curl and has no \
                 MOZ_AUTOMATION check, so a crash of a harness launch would reach Mozilla; pass --crash-upload \
                 to run it with the real crash-reporter behaviour"
            ));
        }
    }
    Ok(())
}

/// SR-O24: `check_trees` on the tree a launch is about to start, by its
/// own version: `application.ini` `[App] Version`, else `platform.ini`
/// `[Build] Milestone`. Called where every harness launch of a quiescent
/// tree starts (`session_launch::session_launch`,
/// `updater::relaunch_on_profile_ui`, `verify_startup`, `stamp_profile`),
/// so `--relaunch <run>`, `--session-seq <dir>:<exit>` steps, mix trees,
/// seeds and repairs are covered whatever path picked the tree. A tree
/// with neither file is let through (Firefox runs on its compiled-in app
/// data; such a tree can only be a damaged harness tree, its binaries
/// from FROM / TO, which `run()` checked). The mid-update spawns (sweep
/// strays, the updater's callback) are not checked here: their tree is
/// FROM / TO / a `--chain-mar` / `--chain-next` TO2, each checked before
/// the sweep, and its `application.ini` may be mid-rename then.
pub fn check_install(install: &Path, label: &str) -> Result<(), String> {
    if crash_upload() {
        return Ok(());
    }
    let version = crate::mar::read_ini_value(&install.join("application.ini"), "App", "Version")
        .or_else(|| crate::mar::read_ini_value(&install.join("platform.ini"), "Build", "Milestone"));
    match version {
        Some(v) => check_trees(&[(&format!("{label} ({})", install.display()), &v)]),
        None => Ok(()),
    }
}

/// SR-O23: what a `crashreporter.exe` is doing, from its command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientKind {
    /// `crashreporter.exe <dump>` (`LaunchProgram`): a crash.
    Crash,
    /// `--ping-cleanup` (`CrashManager` maintenance, 57 s after startup).
    PingCleanup,
    /// `--send-ping` (`CrashManager`: a child crash, a crash event found).
    SendPing,
    /// `--analyze` (`CrashService`: a child crash's minidump).
    Analyze,
}

impl ClientKind {
    pub fn is_crash(self) -> bool {
        self == ClientKind::Crash
    }

    pub fn label(self) -> &'static str {
        match self {
            ClientKind::Crash => "crash client",
            ClientKind::PingCleanup => "--ping-cleanup (CrashManager maintenance)",
            ClientKind::SendPing => "--send-ping (CrashManager crash ping)",
            ClientKind::Analyze => "--analyze (CrashService minidump analysis)",
        }
    }
}

/// The first argument after the program in a Windows command line.
fn first_arg(cmdline: &str) -> &str {
    let s = cmdline.trim_start();
    let rest = if let Some(r) = s.strip_prefix('"') {
        r.find('"').map_or("", |i| &r[i + 1..])
    } else {
        s.find(char::is_whitespace).map_or("", |i| &s[i..])
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    rest.split(|c: char| c.is_whitespace() || c == '"').next().unwrap_or("")
}

/// Classify a `crashreporter.exe` command line; `None` (unreadable) and any
/// other option (`--memtest`, run inside a crash flow) count as a crash.
pub fn client_kind(cmdline: Option<&str>) -> ClientKind {
    match cmdline.map(first_arg) {
        Some("--ping-cleanup") => ClientKind::PingCleanup,
        Some("--send-ping") => ClientKind::SendPing,
        Some("--analyze") => ClientKind::Analyze,
        _ => ClientKind::Crash,
    }
}

/// `<APPDATA>\Mozilla\Firefox\Crash Reports\pending`, with the developer's
/// own `APPDATA` (before `apply_env`).
fn real_pending_dir() -> Option<PathBuf> {
    let appdata = host_var("APPDATA")?;
    Some(PathBuf::from(appdata).join("Mozilla").join("Firefox").join("Crash Reports").join("pending"))
}

/// The isolated home's `pending\` (SR-O23; also for `--cleanup`, parsed
/// before `apply_env`).
fn isolated_pending_dir() -> Option<PathBuf> {
    let home = match isolated_home() {
        Some(h) => h.to_path_buf(),
        None => work_dir()?.join(HOME_DIR),
    };
    Some(home.join(r"AppData\Roaming\Mozilla\Firefox\Crash Reports\pending"))
}

fn work_dir() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    Some(std::path::absolute(cwd.join("work")).unwrap_or_else(|_| cwd.join("work")))
}

fn lower(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// A crash of a harness profile: under `work\`, or a profile (e.g. on a
/// `--profile-root` volume) whose `user.js` carries SR-O21's pref.
fn harness_profile(profile: &Path, work: &Path) -> bool {
    let (p, w) = (lower(profile), lower(work));
    if p.starts_with(&format!("{w}\\")) {
        return true;
    }
    fs::read_to_string(profile.join("user.js"))
        .is_ok_and(|js| js.contains(&format!("\"{}\"", crate::updater::GLEAN_PORT_PREF)))
}

fn first_line(s: &str, n: usize) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    if l.chars().count() > n {
        format!("{}...", l.chars().take(n).collect::<String>())
    } else {
        l.to_string()
    }
}

/// Move (rename, or copy + delete across volumes: `%APPDATA%` is on C:),
/// retried on a sharing violation only: the client was just terminated and
/// may still hold a file for a moment.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    const NOT_SAME_DEVICE: i32 = 17;
    const SHARING_VIOLATION: i32 = 32;
    let mut tries = 0;
    loop {
        let r = match fs::rename(from, to) {
            Err(e) if e.raw_os_error() == Some(NOT_SAME_DEVICE) => fs::copy(from, to).and_then(|_| fs::remove_file(from)),
            r => r,
        };
        match r {
            Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) && tries < 15 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            r => return r,
        }
    }
}

/// Move every harness crash report out of `pending\` into
/// `work\crash-reports\` (all `<id>.*` files), with a line per report in
/// its `index.txt`. Returns one line per report moved (or failed). Does
/// nothing with `--crash-upload`.
pub fn contain_pending(when: &str) -> Vec<String> {
    let mut out = Vec::new();
    if crash_upload() {
        return out;
    }
    let Some(work) = work_dir() else {
        return out;
    };
    // SR-O23: the isolated pending\ holds only harness reports; the real
    // one, those from before SR-O23 (filtered).
    if let Some(p) = isolated_pending_dir() {
        contain_dir(&p, true, &work, when, &mut out);
    }
    if let Some(p) = real_pending_dir() {
        contain_dir(&p, false, &work, when, &mut out);
    }
    out
}

fn contain_dir(pending: &Path, all: bool, work: &Path, when: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(pending) else {
        return;
    };
    let dest = work.join("crash-reports");
    let mut extras: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("extra")))
        .collect();
    extras.sort();
    for extra in extras {
        let Some(id) = extra.file_stem().map(|s| s.to_string_lossy().into_owned()) else { continue };
        // Retried: a client terminated a moment ago may still hold it.
        let mut read = fs::read_to_string(&extra);
        for _ in 0..15 {
            if read.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            read = fs::read_to_string(&extra);
        }
        let text = match read {
            Ok(t) => t,
            Err(e) => {
                out.push(format!("SR-O22: cannot read {} ({e}), left in pending\\", extra.display()));
                continue;
            }
        };
        let json = serde_json::from_str::<serde_json::Value>(&text).ok();
        if json.is_none() && !all {
            continue;
        }
        let get = |k: &str| json.as_ref().and_then(|j| j.get(k)).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let profile = get("ProfileDirectory");
        if !all && (profile.is_empty() || !harness_profile(Path::new(&profile), work)) {
            continue;
        }
        if let Err(e) = fs::create_dir_all(&dest) {
            out.push(format!("SR-O22: cannot create {}: {e}", dest.display()));
            return;
        }
        let prefix = format!("{id}.");
        let files: Vec<PathBuf> = fs::read_dir(pending)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&prefix)))
                    .collect()
            })
            .unwrap_or_default();
        let mut moved = Vec::new();
        let mut failed = Vec::new();
        for f in &files {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            match move_file(f, &dest.join(&name)) {
                Ok(()) => moved.push(name),
                Err(e) => failed.push(format!("{name} ({e})")),
            }
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let line = format!(
            "{} {id} ({when}): Version {} BuildID {} CrashTime {} ProfileDirectory {} MozCrashReason {:?}; moved {}{}",
            crate::session::fmt_ms(now),
            get("Version"),
            get("BuildID"),
            get("CrashTime"),
            profile,
            first_line(&get("MozCrashReason"), 100),
            moved.join(", "),
            if failed.is_empty() { String::new() } else { format!("; NOT moved: {}", failed.join(", ")) },
        );
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dest.join("index.txt")) {
            let _ = writeln!(f, "{line}");
        }
        out.push(format!(
            "SR-O22: harness crash report {id} moved out of {} to {}{}",
            pending.display(),
            dest.display(),
            if failed.is_empty() { String::new() } else { format!(" (NOT moved: {})", failed.join(", ")) },
        ));
    }
}

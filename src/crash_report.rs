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
//!   client's Glean (152+, bug 2033104; 148-151 only check
//!   `XPCSHELL_TEST_PROFILE_DIR`) then drops its uploader and its server
//!   (`crashping/src/lib.rs` `init_with_no_lock`, the test-harness switch),
//!   so Glean's default `HttpUploader` answers 200 without any request
//!   (`glean/src/net/http_uploader.rs`) and the ping is deleted, not left
//!   pending in the shared store. In Firefox (release build) the variable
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
//! - after a teardown that found `crashreporter.exe` (`contain_pending`,
//!   from `updater::kill_firefox_in`) and with `--cleanup`: the harness's
//!   crash reports (`.extra` `ProfileDirectory` under `work\`, or a profile
//!   whose `user.js` has SR-O21's pref) are moved out of `pending\` into
//!   `work\crash-reports\` (`index.txt`), so the developer's own Firefox
//!   never offers to submit them. Not with `--crash-upload`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Set the two variables in the harness's own environment (called once
/// from `main`, after the arguments, before any thread or child process).
pub fn apply_env() {
    if crash_upload() {
        return;
    }
    std::env::set_var(AUTOMATION_ENV, "1");
    std::env::set_var(REPORT_URL_ENV, DEAD_REPORT_URL);
}

/// True if a 152+ `crashreporter.exe`'s Glean fakes its uploads (the
/// client checks that the variable is present).
pub fn ping_faked() -> bool {
    std::env::var_os(AUTOMATION_ENV).is_some()
}

/// `Environment:` line field.
pub fn short() -> &'static str {
    if ping_faked() {
        "faked"
    } else {
        "REAL"
    }
}

/// `environment.txt` line.
pub fn text() -> String {
    let why = if crash_upload() { "--crash-upload" } else { "default" };
    let ping = if ping_faked() {
        format!(
            "faked, no request ({AUTOMATION_ENV}={}: a 152+ crashreporter.exe's Glean has no uploader; 140-151 still send)",
            std::env::var(AUTOMATION_ENV).unwrap_or_default()
        )
    } else {
        format!("REAL ({AUTOMATION_ENV} unset: crashreporter.exe uploads to the crashed profile's prefs.js toolkit.telemetry.server)")
    };
    let report = match std::env::var(REPORT_URL_ENV) {
        Ok(u) if u == DEAD_REPORT_URL => format!("to a dead loopback URL ({REPORT_URL_ENV})"),
        Ok(u) => format!("to {u} ({REPORT_URL_ENV}, inherited)"),
        Err(_) => "to the .extra's ServerURL (real)".to_string(),
    };
    let moved = if crash_upload() { "left in pending\\" } else { "moved to work\\crash-reports\\" };
    format!("crash ping {ping}; report submission {report}; harness crash reports {moved} [{why}]")
}

/// `%APPDATA%\Mozilla\Firefox\Crash Reports\pending`.
fn pending_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(appdata).join("Mozilla").join("Firefox").join("Crash Reports").join("pending"))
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
    let (Some(pending), Some(work)) = (pending_dir(), work_dir()) else {
        return out;
    };
    let Ok(entries) = fs::read_dir(&pending) else {
        return out;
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
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let get = |k: &str| json.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let profile = get("ProfileDirectory");
        if profile.is_empty() || !harness_profile(Path::new(&profile), &work) {
            continue;
        }
        if let Err(e) = fs::create_dir_all(&dest) {
            out.push(format!("SR-O22: cannot create {}: {e}", dest.display()));
            return out;
        }
        let prefix = format!("{id}.");
        let files: Vec<PathBuf> = fs::read_dir(&pending)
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
    out
}

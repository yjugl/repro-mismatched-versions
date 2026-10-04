//! Session-store files of a Firefox profile (SR-B1): the mozlz4 codec, a
//! summary of each session file, the profile's session prefs, and the on-disk
//! verdicts (the file Firefox would load, and where the seeded tabs survive).
//! Pure: file reads only (and the `--mozlz4` debug writes), no process launching.
//!
//! Facts used (at FIREFOX_157_0b1_RELEASE):
//! file keys and load order `SessionFile.sys.mjs:73-163` (clean, recovery,
//! recoveryBackup, cleanBackup, then upgradeBackup only when
//! `browser.sessionstore.upgradeBackup.latestBuildID` names it); a file loads
//! only if it parses and its `version` is `["sessionrestore", n <= 1]`
//! (`SessionFile.sys.mjs:245-266`, `SessionStore.sys.mjs:8889-8906`); a crash is
//! a `sessionCheckpoints.json` without `sessionstore-final-state-write-complete`
//! (`SessionStartup.sys.mjs:222-264`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// mozlz4 magic: `mozLz40\0`, then the decompressed size (`u32` LE), then one LZ4 block.
pub const MOZLZ4_MAGIC: &[u8; 8] = b"mozLz40\0";

/// Seeded URLs are recognized by this path prefix, any scheme, host and port.
pub const SEED_PATH_PREFIX: &str = "/bug1681745-repro/session/";

/// Decode a mozlz4 buffer.
pub fn mozlz4_decode(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 12 {
        return Err(format!("too short for a mozlz4 header ({} bytes)", data.len()));
    }
    if &data[..8] != MOZLZ4_MAGIC {
        return Err("not mozlz4 (bad magic)".to_string());
    }
    let size = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let out = lz4_flex::block::decompress(&data[12..], size).map_err(|e| format!("lz4: {e}"))?;
    if out.len() != size {
        return Err(format!("lz4: {} bytes decompressed, header says {size}", out.len()));
    }
    Ok(out)
}

/// Encode a buffer as mozlz4 (the format `IOUtils.writeJSON(.., {compress: true})` writes).
pub fn mozlz4_encode(data: &[u8]) -> Result<Vec<u8>, String> {
    let size = u32::try_from(data.len()).map_err(|_| format!("{} bytes: too large for mozlz4", data.len()))?;
    let mut out = Vec::with_capacity(12 + data.len() / 2);
    out.extend_from_slice(MOZLZ4_MAGIC);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&lz4_flex::block::compress(data));
    Ok(out)
}

/// `--mozlz4 decode|encode <IN> <OUT>` and `--mozlz4 check <PATH>...` (debugging).
pub fn mozlz4_cmd(mode: &str, paths: &[PathBuf]) -> Result<std::process::ExitCode, String> {
    match mode {
        "decode" | "encode" => {
            let [input, output] = paths else {
                return Err(format!("--mozlz4 {mode} takes <IN> <OUT>"));
            };
            let data = std::fs::read(input).map_err(|e| format!("{}: {e}", input.display()))?;
            let out = if mode == "decode" { mozlz4_decode(&data) } else { mozlz4_encode(&data) }
                .map_err(|e| format!("{}: {e}", input.display()))?;
            std::fs::write(output, &out).map_err(|e| format!("{}: {e}", output.display()))?;
            println!("{mode}: {} ({} bytes) -> {} ({} bytes)", input.display(), data.len(), output.display(), out.len());
            Ok(std::process::ExitCode::SUCCESS)
        }
        "check" => {
            // Every *lz4* session file under PATHs: decode, parse, encode,
            // decode again, compare. Exit 0 iff all pass.
            let mut files = Vec::new();
            for p in paths {
                collect_session_files(p, &mut files);
            }
            if files.is_empty() {
                return Err("--mozlz4 check: no session file (*.jsonlz4, *.baklz4, upgrade.jsonlz4-*) found".to_string());
            }
            files.sort();
            let mut failed = 0usize;
            for f in &files {
                match roundtrip(f) {
                    Ok(msg) => println!("ok    {} | {msg}", f.display()),
                    Err(e) => {
                        failed += 1;
                        println!("FAIL  {} | {e}", f.display());
                    }
                }
            }
            println!("--mozlz4 check: {} file(s), {} ok, {failed} failed", files.len(), files.len() - failed);
            Ok(if failed == 0 { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE })
        }
        other => Err(format!("bad --mozlz4 mode: {other} (decode|encode|check)")),
    }
}

fn is_session_file_name(name: &str) -> bool {
    name.ends_with(".jsonlz4") || name.ends_with(".baklz4") || name.starts_with("upgrade.jsonlz4-")
}

fn collect_session_files(p: &Path, out: &mut Vec<PathBuf>) {
    if p.is_file() {
        out.push(p.to_path_buf());
        return;
    }
    let Ok(rd) = std::fs::read_dir(p) else { return };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            collect_session_files(&path, out);
        } else if ft.is_file() && is_session_file_name(&e.file_name().to_string_lossy()) {
            out.push(path);
        }
    }
}

/// decode -> parse -> encode -> decode: the JSON must come back identical.
fn roundtrip(f: &Path) -> Result<String, String> {
    let data = std::fs::read(f).map_err(|e| format!("read: {e}"))?;
    let json = mozlz4_decode(&data)?;
    let v: Value = serde_json::from_slice(&json).map_err(|e| format!("JSON: {e}"))?;
    let again = mozlz4_decode(&mozlz4_encode(&json)?)?;
    if again != json {
        return Err("re-encoded file decodes to different bytes".to_string());
    }
    let v2: Value = serde_json::from_slice(&again).map_err(|e| format!("JSON after re-encode: {e}"))?;
    if v2 != v {
        return Err("re-encoded file parses to a different value".to_string());
    }
    let s = summarize(&v);
    Ok(format!(
        "{} -> {} bytes, version {}{}, {} window(s), {} tab(s)",
        data.len(),
        json.len(),
        s.version,
        if s.compatible { "" } else { " (INCOMPATIBLE)" },
        s.state.windows.len(),
        s.state.tab_count()
    ))
}

// ---------------------------------------------------------------------------
// One session file

/// Tabs of one window: each tab's current entry URL.
#[derive(Clone, Debug, Default)]
pub struct WindowSummary {
    pub tabs: Vec<String>,
    pub closed_tabs: usize,
    /// Current entry URL of each `_closedTabs` item (`.state`): a deferred
    /// launch puts the previous session's tabs there
    /// (`persist_closed_tabs_between_sessions`, SR0-run).
    pub closed_urls: Vec<String>,
    /// SR7-run: seeded-or-not URLs of the session an `about:sessionrestore`
    /// tab carries in its form data (`formdata.id.sessionData`, the crashed
    /// session the crash-loop interstitial offers: open tabs, closed tabs /
    /// windows and `lastSessionState` of that copy). SR-O16: also of a
    /// recently closed `about:sessionrestore` tab (reopened, it offers the
    /// same session).
    pub interstitial_urls: Vec<String>,
}

/// Windows of a session state (the top level, or its `lastSessionState`).
#[derive(Clone, Debug, Default)]
pub struct StateSummary {
    pub windows: Vec<WindowSummary>,
    pub closed_windows: usize,
    /// Tab URLs of the `_closedWindows` (open and closed tabs of each).
    pub closed_window_urls: Vec<String>,
}

impl StateSummary {
    pub fn tab_count(&self) -> usize {
        self.windows.iter().map(|w| w.tabs.len()).sum()
    }
    pub fn closed_tabs(&self) -> usize {
        self.windows.iter().map(|w| w.closed_tabs).sum()
    }
    /// Seeded URL paths of the open tabs.
    pub fn seeded(&self) -> BTreeSet<String> {
        self.windows.iter().flat_map(|w| w.tabs.iter()).filter_map(|u| seed_path(u)).collect()
    }
    /// Seeded URL paths reachable as recently closed tabs or windows
    /// (History > Recently Closed Tabs / Windows), not restored at startup.
    pub fn closed_seeded(&self) -> BTreeSet<String> {
        self.windows
            .iter()
            .flat_map(|w| w.closed_urls.iter())
            .chain(self.closed_window_urls.iter())
            .filter_map(|u| seed_path(u))
            .collect()
    }
    /// SR7-run: seeded URL paths held only by an `about:sessionrestore` tab's
    /// form data (restored if the user clicks "Restore Session").
    pub fn interstitial_seeded(&self) -> BTreeSet<String> {
        self.windows.iter().flat_map(|w| w.interstitial_urls.iter()).filter_map(|u| seed_path(u)).collect()
    }
    fn tabs_line(&self) -> String {
        let per: Vec<String> = self.windows.iter().map(|w| w.tabs.len().to_string()).collect();
        format!(
            "{} window(s), tabs [{}], closed: {} window(s), {} tab(s)",
            self.windows.len(),
            per.join(","),
            self.closed_windows,
            self.closed_tabs()
        )
    }
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    /// `version` as JSON text (`["sessionrestore",1]`), `(none)` if absent.
    pub version: String,
    /// `isFormatVersionCompatible`: a file that is not is skipped at load.
    pub compatible: bool,
    pub state: StateSummary,
    /// `session.state`: no longer written by 152-157 (only read as the crash
    /// fallback, `SessionStartup.sys.mjs:256`), reported if present.
    pub session_state: Option<String>,
    pub last_update: Option<i64>,
    pub start_time: Option<i64>,
    pub recent_crashes: Option<i64>,
    /// `lastSessionState` (a deferred session written back, SR-A1 section 4).
    pub last_session: Option<StateSummary>,
}

fn summarize_window(w: &Value) -> WindowSummary {
    let closed: Vec<&Value> = w.get("_closedTabs").and_then(Value::as_array).map(|c| c.iter().collect()).unwrap_or_default();
    WindowSummary {
        tabs: w.get("tabs").and_then(Value::as_array).map(|ts| ts.iter().map(tab_url).collect()).unwrap_or_default(),
        closed_tabs: closed.len(),
        closed_urls: closed.iter().filter_map(|c| c.get("state")).map(tab_url).collect(),
        // SR-O16: also a recently closed `about:sessionrestore` tab (a page-1
        // launch defers a closed interstitial window into `_closedTabs`).
        interstitial_urls: w
            .get("tabs")
            .and_then(Value::as_array)
            .map(|ts| ts.iter().collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .chain(closed.iter().filter_map(|c| c.get("state")))
            .flat_map(interstitial_urls)
            .collect(),
    }
}

/// SR7-run: the URLs of the session held by an `about:sessionrestore` tab
/// (`formdata.id.sessionData`, an object when `initSession` built it, a JSON
/// string once the page's textarea was collected), empty for any other tab.
fn interstitial_urls(tab: &Value) -> Vec<String> {
    if tab_url(tab) != "about:sessionrestore" {
        return Vec::new();
    }
    let Some(data) = tab.get("formdata").and_then(|f| f.get("id")).and_then(|i| i.get("sessionData")) else {
        return Vec::new();
    };
    let parsed;
    let data = match data.as_str() {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(v) => {
                parsed = v;
                &parsed
            }
            Err(_) => return Vec::new(),
        },
        None => data,
    };
    let s = summarize_state(data);
    let mut out: Vec<String> = s.windows.iter().flat_map(|w| w.tabs.iter().chain(w.closed_urls.iter())).cloned().collect();
    out.extend(s.closed_window_urls);
    if let Some(last) = data.get("lastSessionState") {
        let l = summarize_state(last);
        out.extend(l.windows.into_iter().flat_map(|w| w.tabs.into_iter().chain(w.closed_urls)));
    }
    out
}

fn summarize_state(v: &Value) -> StateSummary {
    let windows = v.get("windows").and_then(Value::as_array).map(|ws| ws.iter().map(summarize_window).collect()).unwrap_or_default();
    let closed: Vec<WindowSummary> =
        v.get("_closedWindows").and_then(Value::as_array).map(|ws| ws.iter().map(summarize_window).collect()).unwrap_or_default();
    StateSummary {
        windows,
        closed_windows: closed.len(),
        closed_window_urls: closed.into_iter().flat_map(|w| w.tabs.into_iter().chain(w.closed_urls)).collect(),
    }
}

/// The tab's current entry: `entries[index - 1].url`, `index` defaulting to
/// the last entry and clamped (as `SessionStore` restores it).
fn tab_url(tab: &Value) -> String {
    let entries = tab.get("entries").and_then(Value::as_array);
    let Some(entries) = entries.filter(|e| !e.is_empty()) else {
        return match tab.get("userTypedValue").and_then(Value::as_str) {
            Some(u) => format!("(no entries; typed {u})"),
            None => "(no entries)".to_string(),
        };
    };
    let index = tab.get("index").and_then(Value::as_i64).unwrap_or(entries.len() as i64);
    let i = (index.clamp(1, entries.len() as i64) - 1) as usize;
    entries[i].get("url").and_then(Value::as_str).unwrap_or("(entry without url)").to_string()
}

pub fn summarize(v: &Value) -> SessionSummary {
    let version = v.get("version");
    let compatible = version.and_then(Value::as_array).is_some_and(|a| {
        a.first().and_then(Value::as_str) == Some("sessionrestore")
            && a.get(1)
                .and_then(|n| n.as_f64().or_else(|| n.as_str().and_then(|s| s.trim().parse::<f64>().ok())))
                .is_some_and(|n| n <= 1.0)
    });
    let session = v.get("session");
    let num = |k: &str| session.and_then(|s| s.get(k)).and_then(Value::as_i64);
    SessionSummary {
        version: version.map_or("(none)".to_string(), |x| x.to_string()),
        compatible,
        state: summarize_state(v),
        session_state: session.and_then(|s| s.get("state")).map(|x| x.as_str().map_or(x.to_string(), str::to_string)),
        last_update: num("lastUpdate"),
        start_time: num("startTime"),
        recent_crashes: num("recentCrashes"),
        last_session: v.get("lastSessionState").filter(|x| x.is_object()).map(summarize_state),
    }
}

/// The path of a seeded URL (`/bug1681745-repro/session/...`, query and
/// fragment dropped), whatever the host and port.
pub fn seed_path(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let path = &rest[rest.find('/')?..];
    let path = path.split(['?', '#']).next().unwrap_or(path);
    path.starts_with(SEED_PATH_PREFIX).then(|| path.to_string())
}

#[derive(Clone, Debug)]
pub struct SessionFile {
    /// `clean`, `recovery`, `recoveryBackup`, `cleanBackup`, `upgrade:<id>`.
    pub key: String,
    /// Path relative to the profile.
    pub rel: String,
    pub exists: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    /// Decoded and parsed, or why not (absent files: `Err("absent")`).
    pub summary: Result<SessionSummary, String>,
}

impl SessionFile {
    fn read(profile: &Path, key: &str, rel: &str) -> SessionFile {
        let path = profile.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file());
        let summary = match &meta {
            None => Err("absent".to_string()),
            Some(_) => std::fs::read(&path)
                .map_err(|e| format!("read: {e}"))
                .and_then(|d| mozlz4_decode(&d))
                .and_then(|j| serde_json::from_slice::<Value>(&j).map_err(|e| format!("JSON: {e}")))
                .map(|v| summarize(&v)),
        };
        SessionFile {
            key: key.to_string(),
            rel: rel.to_string(),
            exists: meta.is_some(),
            size: meta.as_ref().map_or(0, |m| m.len()),
            mtime: meta.and_then(|m| m.modified().ok()),
            summary,
        }
    }

    /// Firefox would load it: it parses and its version is compatible.
    pub fn loadable(&self) -> bool {
        self.summary.as_ref().is_ok_and(|s| s.compatible)
    }

    pub fn upgrade_id(&self) -> Option<&str> {
        self.key.strip_prefix("upgrade:")
    }
}

// ---------------------------------------------------------------------------
// Prefs

/// The prefs the session decision depends on (SR-B1 step 4).
pub const SESSION_PREFS: [&str; 4] = [
    "browser.startup.page",
    "browser.sessionstore.resume_session_once",
    "browser.sessionstore.upgradeBackup.latestBuildID",
    "browser.sessionstore.resume_from_crash",
];

/// `user_pref("name", value);` lines of a prefs file: name -> raw value text.
#[derive(Clone, Debug, Default)]
pub struct PrefsFile {
    pub exists: bool,
    pub size: u64,
    pub prefs: BTreeMap<String, String>,
}

impl PrefsFile {
    pub fn read(path: &Path) -> PrefsFile {
        let Ok(bytes) = std::fs::read(path) else { return PrefsFile::default() };
        let text = String::from_utf8_lossy(&bytes);
        let prefs = text.lines().filter_map(parse_user_pref).collect();
        PrefsFile { exists: true, size: bytes.len() as u64, prefs }
    }

    pub fn raw(&self, name: &str) -> Option<&str> {
        self.prefs.get(name).map(String::as_str)
    }

    fn line(&self, label: &str) -> String {
        if !self.exists {
            return format!("{label}: absent");
        }
        let vals: Vec<String> =
            SESSION_PREFS.iter().map(|p| format!("{}={}", short_pref(p), self.raw(p).unwrap_or("(unset)"))).collect();
        format!("{label}: {} bytes; {}", self.size, vals.join(", "))
    }
}

fn short_pref(p: &str) -> &str {
    p.strip_prefix("browser.sessionstore.").or_else(|| p.strip_prefix("browser.")).unwrap_or(p)
}

pub(crate) fn parse_user_pref(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix("user_pref(")?.trim_start();
    let rest = rest.strip_prefix('"')?;
    // The name: a string literal with backslash escapes.
    let mut name = String::new();
    let mut chars = rest.char_indices();
    let mut end = None;
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, n)) = chars.next() {
                    name.push(n);
                }
            }
            '"' => {
                end = Some(i + 1);
                break;
            }
            c => name.push(c),
        }
    }
    let rest = rest[end?..].trim_start().strip_prefix(',')?;
    let value = rest.trim_end().strip_suffix(';')?.trim_end().strip_suffix(')')?.trim();
    Some((name, value.to_string()))
}

fn unquote(raw: &str) -> String {
    serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.trim_matches('"').to_string())
}

// ---------------------------------------------------------------------------
// One profile

#[derive(Clone, Debug)]
pub struct Checkpoints {
    pub size: u64,
    /// Checkpoint names set to true, in file order.
    pub set: Vec<String>,
    pub error: Option<String>,
}

impl Checkpoints {
    /// SessionStartup's crash test: no `sessionstore-final-state-write-complete`.
    pub fn crashed(&self) -> bool {
        !self.set.iter().any(|c| c == "sessionstore-final-state-write-complete")
    }
}

#[derive(Clone, Debug)]
pub struct ProfileSessions {
    pub dir: PathBuf,
    /// The four fixed keys in load order, then every `upgrade.jsonlz4-*`
    /// (sorted by build ID).
    pub files: Vec<SessionFile>,
    pub prefs: PrefsFile,
    pub user_js: PrefsFile,
    pub invalid_prefs: bool,
    pub checkpoints: Option<Checkpoints>,
}

const CHECKPOINT_ORDER: [&str; 9] = [
    "profile-after-change",
    "final-ui-startup",
    "sessionstore-windows-restored",
    "quit-application-granted",
    "quit-application",
    "profile-change-net-teardown",
    "profile-change-teardown",
    "sessionstore-final-state-write-complete",
    "profile-before-change",
];

const FIXED_FILES: [(&str, &str); 4] = [
    ("clean", "sessionstore.jsonlz4"),
    ("recovery", "sessionstore-backups/recovery.jsonlz4"),
    ("recoveryBackup", "sessionstore-backups/recovery.baklz4"),
    ("cleanBackup", "sessionstore-backups/previous.jsonlz4"),
];

/// The on-disk verdict for the seeded tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeedVerdict {
    /// The load pick holds every expected seeded URL; the list is every good
    /// copy (`key`, or `key(last)` when only its `lastSessionState` has them,
    /// or `key(closed)` when only its recently closed tabs / windows do, or
    /// `key(interstitial)` when only an `about:sessionrestore` tab's form data does).
    In(Vec<String>),
    /// Good copies exist, the load pick is not one of them.
    Hidden(Vec<String>),
    Lost,
    /// No expected seed (no `session-seed.txt`, no seeded URL in any file).
    NoSeed,
}

impl std::fmt::Display for SeedVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SeedVerdict::In(k) => write!(f, "IN {}", k.join(", ")),
            SeedVerdict::Hidden(k) => write!(f, "HIDDEN (good copies: {})", k.join(", ")),
            SeedVerdict::Lost => write!(f, "LOST"),
            SeedVerdict::NoSeed => write!(f, "NO-SEED"),
        }
    }
}

/// The seeded URL paths a profile is judged against.
#[derive(Clone, Debug, Default)]
pub struct ExpectedSeed {
    pub paths: BTreeSet<String>,
    /// Where the set comes from (for the report).
    pub source: String,
}

impl ProfileSessions {
    pub fn read(dir: &Path) -> ProfileSessions {
        let mut files: Vec<SessionFile> = FIXED_FILES.iter().map(|(k, rel)| SessionFile::read(dir, k, rel)).collect();
        let mut ups: Vec<String> = std::fs::read_dir(dir.join("sessionstore-backups"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_prefix("upgrade.jsonlz4-")).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        ups.sort();
        for id in ups {
            files.push(SessionFile::read(dir, &format!("upgrade:{id}"), &format!("sessionstore-backups/upgrade.jsonlz4-{id}")));
        }
        let cp_path = dir.join("sessionCheckpoints.json");
        let checkpoints = std::fs::read(&cp_path).ok().map(|b| {
            let (set, error) = match serde_json::from_slice::<Value>(&b) {
                Ok(Value::Object(m)) => {
                    let mut set: Vec<String> = m.iter().filter(|(_, v)| v.as_bool() == Some(true)).map(|(k, _)| k.clone()).collect();
                    // CrashMonitor's order (`CrashMonitor.sys.mjs:39-50`), unknown names last.
                    set.sort_by_key(|k| CHECKPOINT_ORDER.iter().position(|c| c == k).unwrap_or(CHECKPOINT_ORDER.len()));
                    (set, None)
                }
                Ok(_) => (Vec::new(), Some("not a JSON object".to_string())),
                Err(e) => (Vec::new(), Some(format!("JSON: {e}"))),
            };
            Checkpoints { size: b.len() as u64, set, error }
        });
        ProfileSessions {
            dir: dir.to_path_buf(),
            files,
            prefs: PrefsFile::read(&dir.join("prefs.js")),
            user_js: PrefsFile::read(&dir.join("user.js")),
            invalid_prefs: dir.join("Invalidprefs.js").exists(),
            checkpoints,
        }
    }

    /// A pref's value as Firefox starts with it: `user.js` (read after
    /// `prefs.js`) over `prefs.js`; `None` = default.
    pub fn effective(&self, name: &str) -> Option<&str> {
        self.user_js.raw(name).or_else(|| self.prefs.raw(name))
    }

    /// `browser.sessionstore.upgradeBackup.latestBuildID` (empty = none).
    pub fn latest_build_id(&self) -> String {
        self.effective("browser.sessionstore.upgradeBackup.latestBuildID").map(unquote).unwrap_or_default()
    }

    /// The load order with the files Firefox would try: the four fixed keys,
    /// then the upgrade backup `latestBuildID` names (if non-empty).
    pub fn load_order(&self) -> Vec<&SessionFile> {
        let latest = self.latest_build_id();
        let mut order: Vec<&SessionFile> = self.files.iter().take(FIXED_FILES.len()).collect();
        if !latest.is_empty() {
            if let Some(f) = self.files.iter().find(|f| f.upgrade_id() == Some(latest.as_str())) {
                order.push(f);
            }
        }
        order
    }

    /// The file Firefox would load: the first of the load order that parses
    /// with a compatible version.
    pub fn load_pick(&self) -> Option<&SessionFile> {
        self.load_order().into_iter().find(|f| f.loadable())
    }

    /// Upgrade backups `latestBuildID` does not name.
    pub fn orphans(&self) -> Vec<&SessionFile> {
        let latest = self.latest_build_id();
        self.files.iter().filter(|f| f.upgrade_id().is_some_and(|id| id != latest)).collect()
    }

    /// Largest seeded set of any file (open tabs, `lastSessionState` or
    /// closed tabs / windows).
    pub fn largest_seed(&self) -> BTreeSet<String> {
        let mut best = BTreeSet::new();
        for f in &self.files {
            if let Ok(s) = &f.summary {
                let sets = [s.state.seeded(), s.state.closed_seeded(), s.state.interstitial_seeded()];
                for set in sets.into_iter().chain(s.last_session.as_ref().map(StateSummary::seeded)) {
                    if set.len() > best.len() {
                        best = set;
                    }
                }
            }
        }
        best
    }

    /// Good copies: a loadable file whose open tabs, or else whose
    /// `lastSessionState` ("Restore Previous Session"), or else whose recently
    /// closed tabs / windows (SR0-run: where a clean deferred launch keeps the
    /// previous session), hold every expected URL.
    fn good_copies(&self, expected: &ExpectedSeed) -> Vec<(String, &SessionFile)> {
        let mut out = Vec::new();
        for f in &self.files {
            let Ok(s) = &f.summary else { continue };
            if !f.loadable() {
                continue;
            }
            if expected.paths.is_subset(&s.state.seeded()) {
                out.push((f.key.clone(), f));
            } else if s.last_session.as_ref().is_some_and(|l| expected.paths.is_subset(&l.seeded())) {
                out.push((format!("{}(last)", f.key), f));
            } else if expected.paths.is_subset(&s.state.closed_seeded()) {
                out.push((format!("{}(closed)", f.key), f));
            } else if expected.paths.is_subset(&s.state.interstitial_seeded()) {
                out.push((format!("{}(interstitial)", f.key), f));
            }
        }
        out
    }

    pub fn verdict(&self, expected: &ExpectedSeed) -> SeedVerdict {
        if expected.paths.is_empty() {
            return SeedVerdict::NoSeed;
        }
        let good = self.good_copies(expected);
        if good.is_empty() {
            return SeedVerdict::Lost;
        }
        let pick = self.load_pick().map(|f| f.key.clone());
        let keys: Vec<String> = good.iter().map(|(k, _)| k.clone()).collect();
        if good.iter().any(|(_, f)| Some(&f.key) == pick.as_ref()) {
            SeedVerdict::In(keys)
        } else {
            SeedVerdict::Hidden(keys)
        }
    }

    /// `SessionStartup`'s decision as the files predict it (not observed).
    fn predicted_decision(&self) -> String {
        let pick = self.load_pick();
        if pick.is_none() {
            return "NO_SESSION (nothing loadable)".to_string();
        }
        let page = self.effective("browser.startup.page").map(unquote).and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(1);
        let once = self.effective("browser.sessionstore.resume_session_once").is_some_and(|v| v.trim() == "true");
        let from_crash = self.effective("browser.sessionstore.resume_from_crash").is_none_or(|v| v.trim() != "false");
        let crashed = match &self.checkpoints {
            Some(c) => c.crashed(),
            None => pick.and_then(|f| f.summary.as_ref().ok()).is_some_and(|s| s.session_state.as_deref() == Some("running")),
        };
        if page == 3 || once {
            format!("RESUME_SESSION (page {page}{})", if once { ", resume_session_once" } else { "" })
        } else if crashed && from_crash {
            "RECOVER_SESSION (crash, resume_from_crash)".to_string()
        } else {
            format!("DEFER_SESSION (page {page}{})", if crashed { ", crash without resume_from_crash" } else { "" })
        }
    }

    /// The report (`--session-report`, and later `session-status.txt`).
    pub fn report(&self, expected: &ExpectedSeed) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "PROFILE {}", self.dir.display());
        if expected.paths.is_empty() {
            let _ = writeln!(out, "  expected seed: none ({})", expected.source);
        } else {
            let _ = writeln!(out, "  expected seed: {} URL(s) ({})", expected.paths.len(), expected.source);
        }
        let _ = writeln!(out, "  {}", self.prefs.line("prefs.js"));
        let _ = writeln!(out, "  {}", self.user_js.line("user.js "));
        let _ = writeln!(out, "  Invalidprefs.js: {}", if self.invalid_prefs { "PRESENT" } else { "absent" });
        match &self.checkpoints {
            None => {
                let _ = writeln!(out, "  sessionCheckpoints.json: absent (crash test falls back to session.state)");
            }
            Some(c) => {
                let _ = writeln!(
                    out,
                    "  sessionCheckpoints.json: {} bytes, last run {} ({}){}",
                    c.size,
                    if c.crashed() { "CRASHED (no sessionstore-final-state-write-complete)" } else { "exited cleanly" },
                    c.set.join(", "),
                    c.error.as_ref().map_or(String::new(), |e| format!(" [{e}]"))
                );
            }
        }
        let latest = self.latest_build_id();
        let _ = writeln!(out, "  files (load order, then other upgrade backups):");
        let order_keys: Vec<String> = self.load_order().iter().map(|f| f.key.clone()).collect();
        let mut listed: Vec<&SessionFile> = self.load_order();
        for f in &self.files {
            if !order_keys.contains(&f.key) {
                listed.push(f);
            }
        }
        for f in listed {
            let mut tag = String::new();
            if let Some(id) = f.upgrade_id() {
                tag = if id == latest { " [latestBuildID]".to_string() } else { " [ORPHAN: latestBuildID does not name it]".to_string() };
            }
            if !f.exists {
                let _ = writeln!(out, "    {:<22} {:<42} absent", f.key, f.rel);
                continue;
            }
            let mt = f.mtime.map_or("?".to_string(), fmt_system_time);
            match &f.summary {
                Err(e) => {
                    let _ = writeln!(out, "    {:<22} {:<42} {} B, {mt}: UNREADABLE ({e}){tag}", f.key, f.rel, f.size);
                }
                Ok(s) => {
                    let seeded = s.state.seeded();
                    let _ = writeln!(
                        out,
                        "    {:<22} {:<42} {} B, {mt}, version {}{}{tag}",
                        f.key,
                        f.rel,
                        f.size,
                        s.version,
                        if s.compatible { "" } else { " INCOMPATIBLE (skipped at load)" }
                    );
                    let closed_seeded = s.state.closed_seeded();
                    let closed_part = if closed_seeded.is_empty() {
                        String::new()
                    } else {
                        format!(", seeded in closed tabs/windows {}", seed_count(&closed_seeded, expected))
                    };
                    let inter_seeded = s.state.interstitial_seeded();
                    let closed_part = if inter_seeded.is_empty() {
                        closed_part
                    } else {
                        format!("{closed_part}, seeded in about:sessionrestore form data {}", seed_count(&inter_seeded, expected))
                    };
                    let _ = writeln!(out, "      {}, seeded {}{closed_part}", s.state.tabs_line(), seed_count(&seeded, expected));
                    let _ = writeln!(
                        out,
                        "      session: state {}, lastUpdate {}, startTime {}, recentCrashes {}",
                        s.session_state.as_deref().unwrap_or("(absent)"),
                        s.last_update.map_or("(absent)".to_string(), fmt_ms),
                        s.start_time.map_or("(absent)".to_string(), fmt_ms),
                        s.recent_crashes.map_or("(absent)".to_string(), |n| n.to_string())
                    );
                    write_tabs(&mut out, "      ", &s.state);
                    match &s.last_session {
                        None => {
                            let _ = writeln!(out, "      lastSessionState: none");
                        }
                        Some(l) => {
                            let _ = writeln!(out, "      lastSessionState: {}, seeded {}", l.tabs_line(), seed_count(&l.seeded(), expected));
                            write_tabs(&mut out, "        ", l);
                        }
                    }
                }
            }
        }
        if !latest.is_empty() && !self.files.iter().any(|f| f.upgrade_id() == Some(latest.as_str())) {
            let _ = writeln!(out, "    latestBuildID {latest} names a missing upgrade.jsonlz4-{latest}");
        }
        let orphans: Vec<String> = self.orphans().iter().map(|f| f.key.clone()).collect();
        let pick = self.load_pick();
        let _ = writeln!(out, "  load pick: {}", pick.map_or("none (origin empty)".to_string(), |f| f.key.clone()));
        let _ = writeln!(out, "  startup decision (predicted from the files): {}", self.predicted_decision());
        let _ = writeln!(out, "  orphan upgrade backups: {}", if orphans.is_empty() { "none".to_string() } else { orphans.join(", ") });
        let _ = writeln!(out, "  seed: {}", self.verdict(expected));
        out
    }
}

fn seed_count(seeded: &BTreeSet<String>, expected: &ExpectedSeed) -> String {
    if expected.paths.is_empty() {
        return format!("{}", seeded.len());
    }
    format!("{}/{}", seeded.intersection(&expected.paths).count(), expected.paths.len())
}

fn write_tabs(out: &mut String, indent: &str, s: &StateSummary) {
    for (wi, w) in s.windows.iter().enumerate() {
        for (ti, u) in w.tabs.iter().enumerate() {
            let mark = if seed_path(u).is_some() { "*" } else { " " };
            let _ = writeln!(out, "{indent}{mark}w{} t{}: {}", wi + 1, ti + 1, clip(u, 120));
        }
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let head: String = s.chars().take(n).collect();
    format!("{head}...")
}

// ---------------------------------------------------------------------------
// Time formatting (UTC)

fn fmt_system_time(t: SystemTime) -> String {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => fmt_ms(d.as_millis() as i64),
        Err(_) => "?".to_string(),
    }
}

/// `YYYY-MM-DD HH:MM:SS.mmmZ` from ms since the epoch.
pub fn fmt_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{milli:03}Z", sod / 3600, sod / 60 % 60, sod % 60)
}

// ---------------------------------------------------------------------------
// --session-report

/// A directory is a profile if it holds `prefs.js` or session files.
fn is_profile(dir: &Path) -> bool {
    dir.join("prefs.js").is_file() || dir.join("sessionstore.jsonlz4").is_file() || dir.join("sessionstore-backups").is_dir()
}

/// Profiles at or under `dir` (not descending into a profile, nor into
/// install trees and update directories).
pub fn find_profiles(dir: &Path) -> Vec<PathBuf> {
    fn walk(d: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        if is_profile(d) {
            out.push(d.to_path_buf());
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut subs: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| !matches!(e.file_name().to_str(), Some("install" | "install.bak" | "patch" | "updated" | "tobedeleted")))
            .map(|e| e.path())
            .collect();
        subs.sort();
        for s in subs {
            walk(&s, depth - 1, out);
        }
    }
    let mut out = Vec::new();
    walk(dir, 4, &mut out);
    out
}

/// Seeded URL paths listed in a `session-seed.txt` (SR-B3): every
/// whitespace-separated token that is a seeded URL.
pub fn read_seed_file(path: &Path) -> Option<BTreeSet<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.split_whitespace().filter_map(|t| seed_path(t.trim_matches(|c: char| "\"'<>(),;".contains(c)))).collect())
}

/// SR-O12: the seeded URLs themselves (first occurrence of each path, in
/// file order), for a launch whose expected hits are the seed's.
pub fn read_seed_urls(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut seen = BTreeSet::new();
    text.split_whitespace()
        .map(|t| t.trim_matches(|c: char| "\"'<>(),;".contains(c)))
        .filter(|t| seed_path(t).is_some_and(|p| seen.insert(p)))
        .map(str::to_string)
        .collect()
}

/// The expected seed for the profiles of `root`: `session-seed.txt` in `root`
/// (or, for a profile given directly, its parent), else the largest seeded
/// set seen in any of their files.
pub fn expected_seed(root: &Path, profiles: &[ProfileSessions]) -> ExpectedSeed {
    let mut candidates = vec![root.join("session-seed.txt")];
    if let Some(p) = root.parent() {
        candidates.push(p.join("session-seed.txt"));
    }
    for c in candidates {
        if let Some(paths) = read_seed_file(&c) {
            return ExpectedSeed { paths, source: format!("from {}", c.display()) };
        }
    }
    let mut best: (BTreeSet<String>, String) = (BTreeSet::new(), String::new());
    for p in profiles {
        let s = p.largest_seed();
        if s.len() > best.0.len() {
            best = (s, p.dir.display().to_string());
        }
    }
    if best.0.is_empty() {
        ExpectedSeed { paths: best.0, source: "no session-seed.txt, no seeded URL in any file".to_string() }
    } else {
        ExpectedSeed { paths: best.0, source: format!("no session-seed.txt: largest set seen, in {}", best.1) }
    }
}

/// `--session-report <DIR>`: read-only, no prepare.
pub fn report_cmd(dir: &Path) -> Result<std::process::ExitCode, String> {
    if !dir.is_dir() {
        return Err(format!("--session-report: {} is not a directory", dir.display()));
    }
    let dirs = find_profiles(dir);
    if dirs.is_empty() {
        return Err(format!("--session-report: no profile (prefs.js or sessionstore*) at or under {}", dir.display()));
    }
    let profiles: Vec<ProfileSessions> = dirs.iter().map(|d| ProfileSessions::read(d)).collect();
    let expected = expected_seed(dir, &profiles);
    for p in &profiles {
        print!("{}", p.report(&expected));
    }
    Ok(std::process::ExitCode::SUCCESS)
}

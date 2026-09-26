//! `--scanner <ms>` (G15, S6): a security-software-like scanner. A
//! harness thread watches `install/` recursively with `ReadDirectoryChangesW`
//! from before the updater starts, opens every created or renamed file with
//! `GENERIC_READ` and `FILE_SHARE_READ` only (so the updater cannot write,
//! rename or delete it meanwhile) and holds each handle for the given time;
//! several may be open at once. It stops when the updater process exits.
//!
//! Unlike a real minifilter scanner the opens are asynchronous (they follow
//! the change notification by some microseconds to milliseconds), so a file
//! renamed or deleted right after its creation may already be gone.
//!
//! `--scanner-share` (G17) widens the share mode: `rw` adds
//! `FILE_SHARE_WRITE` (the updater can still write a held file, but not
//! rename or delete it: the "without FILE_SHARE_DELETE" scanner of S6),
//! `rwd` adds `FILE_SHARE_DELETE` too (a non-conflicting control).
//! `--scanner-retry <ms>` (G17) retries an open that fails with a sharing
//! violation (err 32: the writer still has the file open) every millisecond
//! or so for up to that long, so the file is scanned once the writer closes
//! it, as an on-close scanner would.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};

/// The scanner's `CreateFileW` share mode (`--scanner-share`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Share {
    /// `FILE_SHARE_READ` (S6, the default).
    Read,
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE`.
    ReadWrite,
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
    All,
}

impl Share {
    pub fn parse(s: &str) -> Option<Share> {
        match s {
            "read" | "r" => Some(Share::Read),
            "rw" => Some(Share::ReadWrite),
            "rwd" => Some(Share::All),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Share::Read => "FILE_SHARE_READ",
            Share::ReadWrite => "FILE_SHARE_READ | FILE_SHARE_WRITE",
            Share::All => "FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE",
        }
    }

    fn flags(self) -> u32 {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        match self {
            Share::Read => FILE_SHARE_READ,
            Share::ReadWrite => FILE_SHARE_READ | FILE_SHARE_WRITE,
            Share::All => FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        }
    }
}

/// `--scanner <ms>` + `--scanner-share`.
#[derive(Clone, Copy, Debug)]
pub struct ScanSpec {
    pub hold_ms: u64,
    pub share: Share,
    /// Retry sharing violations for up to this long (0 = no retry).
    pub retry_ms: u64,
}

/// One scanner open attempt.
pub struct ScanOpen {
    /// Install-relative path, `/`-separated.
    pub rel: String,
    /// "created" or "renamed" (the notification that triggered the open).
    pub action: &'static str,
    /// Milliseconds from the scanner start to the open.
    pub at_ms: u64,
    /// `None` = held; `Some(code)` = the open failed with this Win32 error.
    pub error: Option<u32>,
    /// How long the handle was actually held (0 if the open failed).
    pub held_ms: u64,
    /// `--scanner-retry`: time from the notification to this (final) open
    /// attempt, when it was retried (0 = first try).
    pub waited_ms: u64,
    opened: SystemTime,
    closed: SystemTime,
}

/// An update.log line reporting a failure, with the scanner handles open in
/// that line's (one-second) timestamp.
pub struct FailureLine {
    pub line_no: usize,
    pub msg: String,
    /// The install file named by the line, if any (`/`-separated).
    pub file: Option<String>,
    /// Files the scanner held at some point during that second.
    pub open: Vec<String>,
    /// The named file is among them.
    pub held_named: bool,
}

pub struct ScannerInfo {
    pub hold_ms: u64,
    pub share: Share,
    pub retry_ms: u64,
    /// The watch could not be (re)armed; the scanner stopped early.
    pub watch_error: Option<String>,
    /// Milliseconds from the scanner start to the updater's start.
    pub updater_start_ms: Option<u64>,
    pub stop_ms: u64,
    pub stopped_by: &'static str,
    /// Created / renamed-to notifications seen.
    pub events: usize,
    /// Notification buffer overflows (events lost).
    pub overflows: usize,
    /// Notifications for directories (not opened).
    pub dirs_skipped: usize,
    pub opens: Vec<ScanOpen>,
    pub max_concurrent: usize,
    pub failures: Vec<FailureLine>,
}

pub struct Scanner {
    stop: Arc<AtomicBool>,
    proc: Arc<AtomicUsize>,
    updater_start: Arc<AtomicU64>,
    t0: Instant,
    join: Option<JoinHandle<ScannerInfo>>,
}

impl Scanner {
    /// Start watching `install_dir`; returns once the first
    /// `ReadDirectoryChangesW` is pending (so nothing the updater does is missed).
    pub fn start(install_dir: &Path, spec: ScanSpec) -> Result<Scanner, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let proc = Arc::new(AtomicUsize::new(0));
        let updater_start = Arc::new(AtomicU64::new(0));
        let t0 = Instant::now();
        let (tx, rx) = mpsc::channel();
        let (dir, st, pr, us) = (install_dir.to_path_buf(), stop.clone(), proc.clone(), updater_start.clone());
        let join = thread::spawn(move || watch(dir, spec, st, pr, us, t0, tx));
        match rx.recv() {
            Ok(Ok(())) => Ok(Scanner { stop, proc, updater_start, t0, join: Some(join) }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(format!("--scanner: {e}"))
            }
            Err(_) => Err("--scanner: watch thread died".to_string()),
        }
    }

    /// The updater has started: the scanner stops when this process exits.
    pub fn set_updater(&self, pid: u32) {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        self.updater_start.store(self.t0.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if !h.is_null() {
            self.proc.store(h as usize, Ordering::SeqCst);
        }
    }

    /// Stop (if the updater has not already stopped it) and collect the report.
    pub fn finish(mut self) -> ScannerInfo {
        self.stop.store(true, Ordering::SeqCst);
        self.join.take().expect("scanner thread").join().unwrap_or_else(|_| ScannerInfo {
            hold_ms: 0,
            share: Share::Read,
            retry_ms: 0,
            watch_error: Some("scanner thread panicked".to_string()),
            updater_start_ms: None,
            stop_ms: 0,
            stopped_by: "panic",
            events: 0,
            overflows: 0,
            dirs_skipped: 0,
            opens: Vec::new(),
            max_concurrent: 0,
            failures: Vec::new(),
        })
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn watch(
    dir: PathBuf,
    spec: ScanSpec,
    stop: Arc<AtomicBool>,
    proc: Arc<AtomicUsize>,
    updater_start: Arc<AtomicU64>,
    t0: Instant,
    ready: mpsc::Sender<Result<(), String>>,
) -> ScannerInfo {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    let hold = Duration::from_millis(spec.hold_ms);
    let mut info = ScannerInfo {
        hold_ms: spec.hold_ms,
        share: spec.share,
        retry_ms: spec.retry_ms,
        watch_error: None,
        updater_start_ms: None,
        stop_ms: 0,
        stopped_by: "harness",
        events: 0,
        overflows: 0,
        dirs_skipped: 0,
        opens: Vec::new(),
        max_concurrent: 0,
        failures: Vec::new(),
    };
    let w = wide(&dir);
    let hdir = unsafe {
        CreateFileW(
            w.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if hdir == INVALID_HANDLE_VALUE {
        let _ = ready.send(Err(format!("open {}: {}", dir.display(), std::io::Error::last_os_error())));
        return info;
    }
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let mut ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
    ov.hEvent = event;
    // DWORD-aligned notification buffer (64 KB, the local-volume limit).
    let mut buf: Vec<u32> = vec![0; 16 * 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
    let arm = |buf: &mut Vec<u32>, ov: &mut OVERLAPPED| -> Result<(), String> {
        unsafe { ResetEvent(event) };
        let ok = unsafe {
            ReadDirectoryChangesW(
                hdir,
                buf.as_mut_ptr() as *mut _,
                (buf.len() * 4) as u32,
                1,
                filter,
                std::ptr::null_mut(),
                ov,
                None,
            )
        };
        if ok == 0 {
            Err(format!("ReadDirectoryChangesW: {}", std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    };
    if let Err(e) = arm(&mut buf, &mut ov) {
        let _ = ready.send(Err(e));
        unsafe {
            CloseHandle(event);
            CloseHandle(hdir);
        }
        return info;
    }
    let _ = ready.send(Ok(()));

    // (index into info.opens, handle, release time)
    let mut held: Vec<(usize, HANDLE, Instant)> = Vec::new();
    // --scanner-retry: (rel, action, notification ms, give-up time)
    let mut retry: Vec<(String, &'static str, u64, Instant)> = Vec::new();
    let retry_for = Duration::from_millis(spec.retry_ms);
    let mut pending = true;
    loop {
        // Retry sharing violations (the writer may have closed the file).
        if !retry.is_empty() {
            let mut keep = Vec::new();
            for (rel, action, first_ms, until) in retry.drain(..) {
                let (h, error) = open_for_scan(&dir.join(&rel), spec.share);
                if error == Some(32) && Instant::now() < until {
                    keep.push((rel, action, first_ms, until));
                    continue;
                }
                if error == Some(u32::MAX) {
                    info.dirs_skipped += 1;
                    continue;
                }
                let at_ms = t0.elapsed().as_millis() as u64;
                let t = SystemTime::now();
                info.opens.push(ScanOpen {
                    rel: rel.replace('\\', "/"),
                    action,
                    at_ms,
                    error,
                    held_ms: 0,
                    waited_ms: at_ms - first_ms,
                    opened: t,
                    closed: t,
                });
                if error.is_none() {
                    held.push((info.opens.len() - 1, h, Instant::now() + hold));
                    info.max_concurrent = info.max_concurrent.max(held.len());
                }
            }
            retry = keep;
        }
        // Release expired handles.
        let now = Instant::now();
        held.retain(|&(i, h, until)| {
            if now >= until {
                unsafe { CloseHandle(h) };
                let o = &mut info.opens[i];
                o.closed = SystemTime::now();
                o.held_ms = t0.elapsed().as_millis() as u64 - o.at_ms;
                false
            } else {
                true
            }
        });
        let p = proc.load(Ordering::SeqCst);
        if p != 0 && unsafe { WaitForSingleObject(p as HANDLE, 0) } == WAIT_OBJECT_0 {
            info.stopped_by = "updater exited";
            break;
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if !pending {
            break;
        }
        let timeout = held
            .iter()
            .map(|&(_, _, until)| until.saturating_duration_since(now).as_millis() as u32)
            .min()
            .unwrap_or(5)
            .min(if retry.is_empty() { 5 } else { 1 });
        if unsafe { WaitForSingleObject(event, timeout) } != WAIT_OBJECT_0 {
            continue;
        }
        let mut n: u32 = 0;
        let ok = unsafe { GetOverlappedResult(hdir, &*ov, &mut n, 0) };
        pending = false;
        let records: Vec<(u32, String)> = if ok == 0 {
            info.watch_error = Some(format!("GetOverlappedResult: {}", std::io::Error::last_os_error()));
            Vec::new()
        } else if n == 0 {
            info.overflows += 1;
            Vec::new()
        } else {
            parse_notifications(&buf, n as usize)
        };
        // Re-arm before opening, so no change goes unreported meanwhile.
        match arm(&mut buf, &mut ov) {
            Ok(()) => pending = true,
            Err(e) => info.watch_error = Some(e),
        }
        for (action, rel) in records {
            let action = match action {
                1 => "created",
                5 => "renamed",
                _ => continue,
            };
            info.events += 1;
            let path = dir.join(&rel);
            let at_ms = t0.elapsed().as_millis() as u64;
            let (h, error) = open_for_scan(&path, spec.share);
            if error == Some(u32::MAX) {
                info.dirs_skipped += 1;
                continue;
            }
            if error == Some(32) && spec.retry_ms > 0 {
                retry.push((rel, action, at_ms, Instant::now() + retry_for));
                continue;
            }
            let t = SystemTime::now();
            info.opens.push(ScanOpen {
                rel: rel.replace('\\', "/"),
                action,
                at_ms,
                error,
                held_ms: 0,
                waited_ms: 0,
                opened: t,
                closed: t,
            });
            if error.is_none() {
                held.push((info.opens.len() - 1, h, Instant::now() + hold));
                info.max_concurrent = info.max_concurrent.max(held.len());
            }
        }
    }
    info.stop_ms = t0.elapsed().as_millis() as u64;
    // Retries still pending when the updater exited: recorded as failed.
    for (rel, action, first_ms, _) in retry.drain(..) {
        let t = SystemTime::now();
        info.opens.push(ScanOpen {
            rel: rel.replace('\\', "/"),
            action,
            at_ms: info.stop_ms,
            error: Some(32),
            held_ms: 0,
            waited_ms: info.stop_ms - first_ms,
            opened: t,
            closed: t,
        });
    }
    for (i, h, _) in held.drain(..) {
        unsafe { CloseHandle(h) };
        let o = &mut info.opens[i];
        o.closed = SystemTime::now();
        o.held_ms = info.stop_ms - o.at_ms;
    }
    if pending {
        let mut n = 0u32;
        unsafe {
            CancelIoEx(hdir, &*ov);
            GetOverlappedResult(hdir, &*ov, &mut n, 1);
        }
    }
    unsafe {
        CloseHandle(event);
        CloseHandle(hdir);
    }
    let p = proc.swap(0, Ordering::SeqCst);
    if p != 0 {
        unsafe { CloseHandle(p as HANDLE) };
    }
    let us = updater_start.load(Ordering::SeqCst);
    info.updater_start_ms = (us != 0).then(|| us - 1);
    info
}

/// `(action, relative path)` of each `FILE_NOTIFY_INFORMATION` record.
fn parse_notifications(buf: &[u32], len: usize) -> Vec<(u32, String)> {
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len) };
    let mut out = Vec::new();
    let mut off = 0usize;
    loop {
        if off + 12 > bytes.len() {
            break;
        }
        let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let next = rd(off) as usize;
        let action = rd(off + 4);
        let name_len = rd(off + 8) as usize;
        let start = off + 12;
        if start + name_len > bytes.len() {
            break;
        }
        let name: Vec<u16> = bytes[start..start + name_len]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        out.push((action, String::from_utf16_lossy(&name)));
        if next == 0 {
            break;
        }
        off += next;
    }
    out
}

/// `CreateFileW(GENERIC_READ, <share>)`. Error `u32::MAX` = a directory
/// (not opened).
fn open_for_scan(path: &Path, share: Share) -> (HANDLE, Option<u32>) {
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, INVALID_FILE_ATTRIBUTES,
        OPEN_EXISTING,
    };
    let w = wide(path);
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return (std::ptr::null_mut(), Some(u32::MAX));
    }
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ,
            share.flags(),
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        (std::ptr::null_mut(), Some(unsafe { GetLastError() }))
    } else {
        (h, None)
    }
}

fn unix_secs(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// UNIX seconds of an update.log timestamp (`2026-09-26 08:58:33+0200: ...`).
fn log_time(line: &str) -> Option<i64> {
    let b = line.trim_start_matches('\u{feff}').as_bytes();
    if b.len() < 24 || b[4] != b'-' || b[10] != b' ' || b[19] != b'+' && b[19] != b'-' {
        return None;
    }
    let num = |a: usize, z: usize| std::str::from_utf8(&b[a..z]).ok()?.parse::<i64>().ok();
    let days = days_from_civil(num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let secs = days * 86400 + num(11, 13)? * 3600 + num(14, 16)? * 60 + num(17, 19)?;
    let off = num(20, 22)? * 3600 + num(22, 24)? * 60;
    Some(if b[19] == b'+' { secs - off } else { secs + off })
}

/// The install-relative file a log line names (the first path under
/// `install_dir`), `/`-separated.
fn named_file(msg: &str, install_dir: &Path) -> Option<String> {
    let prefix = install_dir.to_string_lossy().to_lowercase();
    let lower = msg.to_lowercase();
    let i = lower.find(&prefix)?;
    let rest = &msg[i + prefix.len()..];
    let rest = rest.strip_prefix(['\\', '/'])?;
    let end = rest.find(|c: char| c.is_whitespace() || c == ',').unwrap_or(rest.len());
    let f = rest[..end].trim_end_matches(['.', ':']).replace('\\', "/");
    (!f.is_empty()).then_some(f)
}

impl ScannerInfo {
    /// Match the update.log failure lines (`failed`, `err: `, `error`) with
    /// the handles the scanner held during their second.
    pub fn correlate(&mut self, update_log: &Path, install_dir: &Path) {
        let text = std::fs::read_to_string(update_log).unwrap_or_default();
        self.failures.clear();
        for (i, line) in text.lines().enumerate() {
            let msg = crate::logscan::log_msg(line);
            let l = msg.to_lowercase();
            if !(l.contains("failed") || l.contains("err: ") || l.contains("error")) {
                continue;
            }
            let file = named_file(msg, install_dir);
            let mut open: Vec<String> = Vec::new();
            if let Some(ts) = log_time(line) {
                let (a, z) = (ts as f64, ts as f64 + 1.0);
                for o in self.opens.iter().filter(|o| o.error.is_none()) {
                    if unix_secs(o.opened) < z && unix_secs(o.closed) >= a && !open.contains(&o.rel) {
                        open.push(o.rel.clone());
                    }
                }
            }
            let held_named = file.as_ref().is_some_and(|f| open.iter().any(|r| r.eq_ignore_ascii_case(f)));
            self.failures.push(FailureLine { line_no: i + 1, msg: msg.trim().to_string(), file, open, held_named });
        }
    }

    pub fn held(&self) -> usize {
        self.opens.iter().filter(|o| o.error.is_none()).count()
    }

    /// Summary for the report; `full` adds every open and failure line (scanner.txt).
    pub fn render(&self, full: bool) -> String {
        use std::collections::BTreeMap;
        let mut errs: BTreeMap<u32, usize> = BTreeMap::new();
        for o in &self.opens {
            if let Some(e) = o.error {
                *errs.entry(e).or_default() += 1;
            }
        }
        let err_txt = if errs.is_empty() {
            String::new()
        } else {
            format!(": {}", errs.iter().map(|(e, n)| format!("err {e} x{n}")).collect::<Vec<_>>().join(", "))
        };
        let mut s = format!(
            "scanner ({} ms, GENERIC_READ + {}{}): {} opens ({} held, {} failed{err_txt}), max {} open at once; \
             {} notifications, {} overflows, {} directories skipped; watched +0..+{} ms (updater started at {}, stopped: {})\n",
            self.hold_ms,
            self.share.label(),
            if self.retry_ms > 0 {
                format!(
                    ", err 32 retried up to {} ms: {} opened late",
                    self.retry_ms,
                    self.opens.iter().filter(|o| o.error.is_none() && o.waited_ms > 0).count()
                )
            } else {
                String::new()
            },
            self.opens.len(),
            self.held(),
            self.opens.len() - self.held(),
            self.max_concurrent,
            self.events,
            self.overflows,
            self.dirs_skipped,
            self.stop_ms,
            self.updater_start_ms.map_or("?".to_string(), |ms| format!("+{ms} ms")),
            self.stopped_by,
        );
        if let Some(e) = &self.watch_error {
            s.push_str(&format!("  WATCH ERROR: {e}\n"));
        }
        let cap = if full { usize::MAX } else { 10 };
        let failed: Vec<&ScanOpen> = self.opens.iter().filter(|o| o.error.is_some()).collect();
        for o in failed.iter().take(cap) {
            s.push_str(&format!("  open failed: {} (err {}, +{} ms, {})\n", o.rel, o.error.unwrap_or(0), o.at_ms, o.action));
        }
        if failed.len() > cap {
            s.push_str(&format!("  ... {} more failed opens (scanner.txt)\n", failed.len() - cap));
        }
        let named = self.failures.iter().filter(|f| f.held_named).count();
        s.push_str(&format!(
            "  update.log failure lines: {} ({} naming a file the scanner held in that second)\n",
            self.failures.len(),
            named
        ));
        let shown: Vec<&FailureLine> = if full {
            self.failures.iter().collect()
        } else {
            self.failures.iter().filter(|f| f.held_named).take(cap).collect()
        };
        for f in &shown {
            s.push_str(&format!(
                "    L{}{}: {}\n      names: {}; scanner held that second: {}\n",
                f.line_no,
                if f.held_named { " [NAMED FILE HELD]" } else { "" },
                f.msg,
                f.file.as_deref().unwrap_or("-"),
                if f.open.is_empty() { "(nothing)".to_string() } else { f.open.join(", ") }
            ));
        }
        if !full && named > shown.len() {
            s.push_str(&format!("    ... {} more (scanner.txt)\n", named - shown.len()));
        }
        if full {
            s.push_str("opens (ms from scanner start, trigger, file, result, held ms):\n");
            for o in &self.opens {
                s.push_str(&format!(
                    "  +{:>6} {:<7} {} {}\n",
                    o.at_ms,
                    o.action,
                    o.rel,
                    match o.error {
                        None if o.waited_ms > 0 => format!("held {} ms (after {} ms of err 32)", o.held_ms, o.waited_ms),
                        None => format!("held {} ms", o.held_ms),
                        Some(e) => format!("FAILED err {e}"),
                    }
                ));
            }
        }
        s
    }
}

//! SR-O1: what a launch was doing when it had not exited
//! `HANG_CAPTURE_AFTER` (15 s) after `WM_CLOSE`. `capture` runs while the
//! tree is still alive, the kill stays at `CLOSE_TIMEOUT` (45 s)
//! (`session_launch::drive`, `stray_session::end_stray`), and changes nothing
//! in Firefox: every process of the launch tree (image, parent, kind from the
//! command line, thread count, CPU time used over a 1 s sample: busy or
//! blocked; the process object and its threads' states, 2026-10-04: the first
//! natural captures at 30 s found the tree exiting by itself), every
//! top-level window of those processes (visible or not), and
//! a minidump of each process (`MiniDumpWriteDump`: thread stacks, data
//! segments, memory referenced from the stacks, handles; read with
//! `cdb -z <dmp>` and the Mozilla symbol server, see `CLAUDE.md`), into
//! `<run>/hang-<label>/` with `hang.txt`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::launch_tree;
use crate::updater;

/// CPU sample length.
const CPU_SAMPLE: Duration = Duration::from_secs(1);
/// No new minidump once the capture has taken this long (a starved host:
/// 14 dumps took 200 s under 40 busy loops, SR-O1); the browser and the
/// launcher are dumped first, content processes after.
const DUMP_BUDGET: Duration = Duration::from_secs(20);

/// One process of the launch tree at the capture.
#[derive(Clone, Debug)]
pub struct HangProc {
    pub pid: u32,
    pub ppid: u32,
    pub image: String,
    /// `browser`, `launcher`, `content (<type>)`, or `?`.
    pub kind: String,
    pub threads: u32,
    /// CPU time (user + kernel) used during `CPU_SAMPLE`, ms; `None` = not readable.
    pub cpu_ms: Option<u64>,
    /// The minidump: (file name, bytes), or the error.
    pub dump: Result<(String, u64), String>,
    /// SR-O1 (2026-10-04): the process object at the start of the capture and
    /// after the dumps (`proc_status`: open error, signaled / exit code,
    /// `ProcessExtendedBasicInformation` flags).
    pub status: String,
    pub status_end: String,
    /// Its threads (`SystemProcessInformation`, no handle needed): handle
    /// count, state / wait reason histogram, the oldest thread (main), the
    /// ones that ran during the sample.
    pub thread_states: Vec<String>,
}

/// The capture (`hang.txt`).
#[derive(Clone, Debug)]
pub struct HangCapture {
    pub label: String,
    /// Launch time of the capture (ms after the start) and how long after `WM_CLOSE`.
    pub at_ms: u64,
    pub since_close_ms: u64,
    pub dir: PathBuf,
    pub procs: Vec<HangProc>,
    /// "pid N: <class> '<title>' (visible|hidden)".
    pub windows: Vec<String>,
    /// The console's last non-empty lines at the capture.
    pub console_tail: Vec<String>,
    /// The nsTerminator / AsyncShutdown lines found in the console at the capture.
    pub shutdown_lines: Vec<String>,
    /// `sessionCheckpoints.json` at the capture (CrashMonitor: the topics
    /// reached, in order; `profile-before-change` is written by one of that
    /// phase's blockers), or why not.
    pub checkpoints: Result<Vec<String>, String>,
    pub took_ms: u64,
}

fn kind_of(pid: u32, image: &str, pids: &[u32], entries: &[(u32, u32, String)]) -> String {
    if !image.eq_ignore_ascii_case("firefox.exe") {
        return "helper".to_string();
    }
    let Some(cmd) = launch_tree::command_line_of(pid) else {
        return "?".to_string();
    };
    let lc = cmd.to_lowercase();
    if lc.contains(" -contentproc") {
        // The process type is the command line's last argument.
        let ty = cmd.split_whitespace().last().unwrap_or("?").trim_matches('"').to_string();
        return format!("content ({ty})");
    }
    // The launcher (`--wait-for-browser`) has the browser, a non-content firefox.exe, as its child.
    let child_is_browser = entries.iter().any(|(c, pp, n)| {
        *pp == pid
            && pids.contains(c)
            && n.eq_ignore_ascii_case("firefox.exe")
            && launch_tree::command_line_of(*c).is_some_and(|l| !l.to_lowercase().contains(" -contentproc"))
    });
    if child_is_browser {
        "launcher".to_string()
    } else {
        "browser".to_string()
    }
}

fn thread_counts() -> std::collections::BTreeMap<u32, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut out = std::collections::BTreeMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut e) != 0 {
            loop {
                out.insert(e.th32ProcessID, e.cntThreads);
                if Process32NextW(snap, &mut e) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// User + kernel CPU time of `pid`, in 100 ns units.
fn cpu_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    let ok = unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) } != 0;
    unsafe { CloseHandle(h) };
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    ok.then(|| ft(k) + ft(u))
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
    fn NtQueryInformationProcess(
        handle: windows_sys::Win32::Foundation::HANDLE,
        class: u32,
        info: *mut core::ffi::c_void,
        len: u32,
        ret: *mut u32,
    ) -> i32;
}

/// One thread of `SystemProcessInformation` (x64 `SYSTEM_THREAD_INFORMATION`).
#[derive(Clone, Copy, Debug)]
struct ThreadSample {
    tid: u32,
    create: i64,
    cpu: i64,
    state: u32,
    wait_reason: u32,
    switches: u32,
}

/// Per pid: (handle count, threads), from one `SystemProcessInformation` call.
fn system_threads() -> std::collections::BTreeMap<u32, (u32, Vec<ThreadSample>)> {
    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    let mut out = std::collections::BTreeMap::new();
    let mut buf: Vec<u64> = vec![0; 1 << 17];
    loop {
        let mut ret = 0u32;
        let st = unsafe {
            NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut ret)
        };
        if st == 0xC000_0004u32 as i32 && buf.len() < (1 << 24) {
            // STATUS_INFO_LENGTH_MISMATCH
            buf = vec![0; (ret as usize / 8 + 4096).max(buf.len() * 2)];
            continue;
        }
        if st < 0 {
            return out;
        }
        break;
    }
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), buf.len() * 8) };
    let rd32 = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    let rd64 = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap());
    let mut off = 0usize;
    loop {
        if off + 0x100 > bytes.len() {
            break;
        }
        let next = rd32(off) as usize;
        let n = rd32(off + 4) as usize;
        let pid = rd64(off + 0x50) as u32;
        let handles = rd32(off + 0x60);
        let mut threads = Vec::new();
        for t in 0..n {
            let o = off + 0x100 + t * 0x50;
            if o + 0x50 > bytes.len() {
                break;
            }
            threads.push(ThreadSample {
                tid: rd64(o + 48) as u32,
                create: rd64(o + 16) as i64,
                cpu: rd64(o) as i64 + rd64(o + 8) as i64,
                switches: rd32(o + 64),
                state: rd32(o + 68),
                wait_reason: rd32(o + 72),
            });
        }
        out.insert(pid, (handles, threads));
        if next == 0 {
            break;
        }
        off += next;
    }
    out
}

const THREAD_STATES: [&str; 10] = [
    "Initialized",
    "Ready",
    "Running",
    "Standby",
    "Terminated",
    "Waiting",
    "Transition",
    "DeferredReady",
    "GateWait",
    "WaitingForProcessInSwap",
];
const WAIT_REASONS: [&str; 43] = [
    "Executive", "FreePage", "PageIn", "PoolAllocation", "DelayExecution", "Suspended", "UserRequest", "WrExecutive",
    "WrFreePage", "WrPageIn", "WrPoolAllocation", "WrDelayExecution", "WrSuspended", "WrUserRequest", "WrEventPair",
    "WrQueue", "WrLpcReceive", "WrLpcReply", "WrVirtualMemory", "WrPageOut", "WrRendezvous", "WrKeyedEvent",
    "WrTerminated", "WrProcessInSwap", "WrCpuRateControl", "WrCalloutStack", "WrKernel", "WrResource", "WrPushLock",
    "WrMutex", "WrQuantumEnd", "WrDispatchInt", "WrPreempted", "WrYieldExecution", "WrFastMutex", "WrGuardedMutex",
    "WrRundown", "WrAlertByThreadId", "WrDeferredPreempt", "WrPhysicalFault", "WrIoRing", "WrMdlCache", "WrRcu",
];

fn thread_state_name(t: &ThreadSample) -> String {
    let st = THREAD_STATES.get(t.state as usize).map(|s| s.to_string()).unwrap_or_else(|| format!("state{}", t.state));
    if t.state == 5 {
        let r = WAIT_REASONS
            .get(t.wait_reason as usize)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("reason{}", t.wait_reason));
        format!("{st}:{r}")
    } else {
        st
    }
}

/// The thread lines of one process: histogram, main thread, busy threads.
fn thread_lines(before: Option<&(u32, Vec<ThreadSample>)>, after: Option<&(u32, Vec<ThreadSample>)>) -> Vec<String> {
    let Some((handles, threads)) = after.or(before) else {
        return vec!["not in SystemProcessInformation".to_string()];
    };
    let mut hist = std::collections::BTreeMap::<String, u32>::new();
    for t in threads {
        *hist.entry(thread_state_name(t)).or_default() += 1;
    }
    let mut lines = vec![format!(
        "{} thread(s), {} handle(s){}: {}",
        threads.len(),
        handles,
        if after.is_none() { " (gone after the sample)" } else { "" },
        hist.iter().map(|(k, v)| format!("{k} x{v}")).collect::<Vec<_>>().join(", ")
    )];
    if let Some(m) = threads.iter().min_by_key(|t| t.create) {
        lines.push(format!(
            "oldest (main) thread {}: {}, CPU {} ms in all, {} context switches",
            m.tid,
            thread_state_name(m),
            m.cpu / 10_000,
            m.switches
        ));
    }
    if let (Some((_, b)), Some((_, a))) = (before, after) {
        let mut busy: Vec<String> = a
            .iter()
            .filter_map(|t| {
                let p = b.iter().find(|x| x.tid == t.tid)?;
                let d = (t.cpu - p.cpu) / 10_000;
                let sw = t.switches.wrapping_sub(p.switches);
                (d > 0 || sw > 0).then(|| format!("{} {} +{} ms +{} sw", t.tid, thread_state_name(t), d, sw))
            })
            .collect();
        let n = busy.len();
        busy.truncate(12);
        lines.push(format!("ran during the sample: {n}{}{}", if n > 0 { ": " } else { "" }, busy.join("; ")));
    }
    lines
}

/// The process object of `pid`: open error, signaled / exit code,
/// `ProcessExtendedBasicInformation` flags.
fn proc_status(pid: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return format!("cannot open: {}", std::io::Error::last_os_error());
    }
    let signaled = unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0;
    let mut code = 0u32;
    let code_ok = unsafe { GetExitCodeProcess(h, &mut code) } != 0;
    // PROCESS_EXTENDED_BASIC_INFORMATION (x64): Size, PROCESS_BASIC_INFORMATION (48 bytes), Flags.
    let mut info = [0u64; 8];
    info[0] = 64;
    let mut ret = 0u32;
    let st = unsafe { NtQueryInformationProcess(h, 0, info.as_mut_ptr().cast(), 64, &mut ret) };
    unsafe { CloseHandle(h) };
    let mut s = format!(
        "{}, exit code {}",
        if signaled { "SIGNALED (exited)" } else { "not signaled" },
        if !code_ok {
            "?".to_string()
        } else if code == 259 {
            "STILL_ACTIVE".to_string()
        } else {
            format!("{code:#x}")
        }
    );
    if st >= 0 && ret >= 60 {
        let flags = info[7] as u32;
        let names = [
            (0, "protected"),
            (1, "wow64"),
            (2, "DELETING"),
            (3, "cross-session"),
            (4, "FROZEN"),
            (5, "background"),
            (6, "strongly-named"),
            (7, "secure"),
            (8, "subsystem"),
        ];
        let set: Vec<&str> = names.iter().filter(|(b, _)| flags & (1 << b) != 0).map(|(_, n)| *n).collect();
        let _ = write!(s, ", flags {:#x} [{}]", flags, set.join(" "));
    } else {
        let _ = write!(s, ", extended info: status {st:#x}");
    }
    s
}

/// A minidump of `pid` into `path` (bytes written).
fn write_dump(pid: u32, path: &Path) -> Result<u64, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        MiniDumpWithDataSegs, MiniDumpWithHandleData, MiniDumpWithIndirectlyReferencedMemory,
        MiniDumpWithProcessThreadData, MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules, MiniDumpWriteDump,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
    let h = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if h.is_null() {
        return Err(format!("open pid {pid}: {}", std::io::Error::last_os_error()));
    }
    let file = fs::File::create(path).map_err(|e| {
        unsafe { CloseHandle(h) };
        format!("create {}: {e}", path.display())
    })?;
    let ty = MiniDumpWithDataSegs
        | MiniDumpWithHandleData
        | MiniDumpWithIndirectlyReferencedMemory
        | MiniDumpWithUnloadedModules
        | MiniDumpWithProcessThreadData
        | MiniDumpWithThreadInfo;
    let ok = unsafe {
        MiniDumpWriteDump(h, pid, file.as_raw_handle() as _, ty, std::ptr::null(), std::ptr::null(), std::ptr::null())
    } != 0;
    let err = std::io::Error::last_os_error();
    unsafe { CloseHandle(h) };
    drop(file);
    if !ok {
        let _ = fs::remove_file(path);
        return Err(format!("MiniDumpWriteDump pid {pid}: {err}"));
    }
    Ok(fs::metadata(path).map(|m| m.len()).unwrap_or(0))
}

/// `write_dump`, then (SR-O1, 2026-10-04: the first natural hang's dumps all
/// failed with ERROR_PARTIAL_COPY) a stacks-only `MiniDumpNormal` retry.
fn write_dump_retry(pid: u32, path: &Path) -> Result<(String, u64), String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match write_dump(pid, path) {
        Ok(n) => Ok((name, n)),
        Err(e) => {
            let small = path.with_extension("normal.dmp");
            let sname = small.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match write_dump_normal(pid, &small) {
                Ok(n) => Ok((format!("{sname} (MiniDumpNormal; the full dump failed: {e})"), n)),
                Err(e2) => Err(format!("{e}; MiniDumpNormal: {e2}")),
            }
        }
    }
}

fn write_dump_normal(pid: u32, path: &Path) -> Result<u64, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::{MiniDumpNormal, MiniDumpWriteDump};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
    let h = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if h.is_null() {
        return Err(format!("open pid {pid}: {}", std::io::Error::last_os_error()));
    }
    let file = fs::File::create(path).map_err(|e| {
        unsafe { CloseHandle(h) };
        format!("create {}: {e}", path.display())
    })?;
    let ok = unsafe {
        MiniDumpWriteDump(h, pid, file.as_raw_handle() as _, MiniDumpNormal, std::ptr::null(), std::ptr::null(), std::ptr::null())
    } != 0;
    let err = std::io::Error::last_os_error();
    unsafe { CloseHandle(h) };
    drop(file);
    if !ok {
        let _ = fs::remove_file(path);
        return Err(format!("MiniDumpWriteDump pid {pid}: {err}"));
    }
    Ok(fs::metadata(path).map(|m| m.len()).unwrap_or(0))
}

/// Every top-level window of `pids` (visible or not).
fn windows_of(pids: &[u32]) -> Vec<String> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    struct Search<'a> {
        pids: &'a [u32],
        found: Vec<String>,
    }
    unsafe extern "system" fn top(h: HWND, l: LPARAM) -> BOOL {
        let s = &mut *(l as *mut Search);
        let mut owner = 0u32;
        GetWindowThreadProcessId(h, &mut owner);
        if s.pids.contains(&owner) {
            let mut buf = [0u16; 512];
            let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
            let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            let vis = if IsWindowVisible(h) != 0 { "visible" } else { "hidden" };
            s.found.push(format!("pid {owner}: {class} '{title}' ({vis})"));
        }
        1
    }
    let mut s = Search { pids, found: Vec::new() };
    unsafe {
        EnumWindows(Some(top), &mut s as *mut Search as LPARAM);
    }
    s.found
}

/// The topics of `<profile>/sessionCheckpoints.json`, in file order.
fn checkpoints_of(profile: &Path) -> Result<Vec<String>, String> {
    let p = profile.join("sessionCheckpoints.json");
    let t = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    // Validated with serde_json, but the order is read from the text
    // (serde_json's map is sorted): `"topic":true` in file order.
    let v: serde_json::Value = serde_json::from_str(&t).map_err(|e| format!("{}: {e}", p.display()))?;
    if !v.is_object() {
        return Err(format!("{}: not an object", p.display()));
    }
    let mut out = Vec::new();
    let mut rest = t.as_str();
    while let Some(a) = rest.find('"') {
        let after = &rest[a + 1..];
        let Some(b) = after.find('"') else { break };
        let key = &after[..b];
        let tail = after[b + 1..].trim_start();
        if let Some(val) = tail.strip_prefix(':') {
            if val.trim_start().starts_with("true") {
                out.push(key.to_string());
            }
        }
        rest = &after[b + 1..];
    }
    Ok(out)
}

/// Capture the hung launch `label` (tree `pids`, console `console`) into
/// `dir` (created). `since_close` = time since `WM_CLOSE`.
pub fn capture(
    label: &str,
    pids: &[u32],
    profile: &Path,
    console: &Path,
    dir: &Path,
    at_ms: u64,
    since_close: Duration,
) -> HangCapture {
    let t0 = Instant::now();
    let checkpoints = checkpoints_of(profile);
    let _ = fs::create_dir_all(dir);
    let entries = updater::process_entries();
    let threads = thread_counts();
    let status: Vec<String> = pids.iter().map(|p| proc_status(*p)).collect();
    let sys_before = system_threads();
    let before: Vec<Option<u64>> = pids.iter().map(|p| cpu_time(*p)).collect();
    let windows = windows_of(pids);
    std::thread::sleep(CPU_SAMPLE);
    let sys_after = system_threads();
    let mut procs = Vec::new();
    // The browser (and launcher) first: content processes last, within the budget.
    let mut order: Vec<usize> = (0..pids.len()).collect();
    let kinds: Vec<String> = pids
        .iter()
        .map(|&pid| {
            let image = entries.iter().find(|(p, _, _)| *p == pid).map(|(_, _, n)| n.clone()).unwrap_or_default();
            kind_of(pid, &image, pids, &entries)
        })
        .collect();
    order.sort_by_key(|&i| match kinds[i].as_str() {
        "browser" => 0,
        "launcher" => 1,
        k if k.starts_with("content (tab)") => 2,
        _ => 3,
    });
    for i in order {
        let pid = pids[i];
        let (ppid, image) =
            entries.iter().find(|(p, _, _)| *p == pid).map(|(_, pp, n)| (*pp, n.clone())).unwrap_or((0, "?".to_string()));
        let cpu_ms = match (before[i], cpu_time(pid)) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a) / 10_000),
            _ => None,
        };
        let kind = kinds[i].clone();
        let name = format!("{}-{pid}.dmp", image.trim_end_matches(".exe"));
        let dump = if t0.elapsed() >= DUMP_BUDGET {
            Err(format!("skipped: the capture took {} s already", t0.elapsed().as_secs()))
        } else {
            write_dump_retry(pid, &dir.join(&name))
        };
        let thread_states = thread_lines(sys_before.get(&pid), sys_after.get(&pid));
        procs.push(HangProc {
            pid,
            ppid,
            image,
            kind,
            threads: threads.get(&pid).copied().unwrap_or(0),
            cpu_ms,
            dump,
            status: status[i].clone(),
            status_end: String::new(),
            thread_states,
        });
    }
    for p in procs.iter_mut() {
        p.status_end = proc_status(p.pid);
    }
    let text = fs::read(console).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let console_tail = lines.iter().rev().take(8).rev().map(|l| l.chars().take(300).collect()).collect();
    let shutdown_lines = lines
        .iter()
        .filter(|l| {
            l.contains("At least one completion condition is taking too long")
                || l.contains("AsyncShutdown timeout")
                || l.contains("RunWatchdog")
                || l.contains("Shutdown hanging")
        })
        .map(|l| l.chars().take(600).collect())
        .collect();
    let cap = HangCapture {
        label: label.to_string(),
        at_ms,
        since_close_ms: since_close.as_millis() as u64,
        dir: dir.to_path_buf(),
        procs,
        windows,
        console_tail,
        shutdown_lines,
        checkpoints,
        took_ms: t0.elapsed().as_millis() as u64,
    };
    let _ = fs::write(dir.join("hang.txt"), cap.render());
    cap
}

impl HangCapture {
    /// One line for a launch report.
    pub fn summary(&self) -> String {
        let busy: Vec<String> = self
            .procs
            .iter()
            .filter(|p| p.cpu_ms.is_some_and(|c| c >= 100))
            .map(|p| format!("{} {} {} ms", p.kind, p.pid, p.cpu_ms.unwrap_or(0)))
            .collect();
        let dumps = self.procs.iter().filter(|p| p.dump.is_ok()).count();
        format!(
            "{} process(es) alive {} ms after WM_CLOSE ({}), last checkpoint {}, {} window(s), {} minidump(s), CPU in 1 s: {}{}; {}",
            self.procs.len(),
            self.since_close_ms,
            self.procs.iter().map(|p| p.kind.clone()).collect::<Vec<_>>().join(", "),
            match &self.checkpoints {
                Ok(c) => c.last().cloned().unwrap_or_else(|| "(none)".to_string()),
                Err(_) => "(unreadable)".to_string(),
            },
            self.windows.len(),
            dumps,
            if busy.is_empty() { "all idle (< 100 ms)".to_string() } else { busy.join(", ") },
            if self.shutdown_lines.is_empty() { String::new() } else { format!("; {} shutdown warning(s)", self.shutdown_lines.len()) },
            self.dir.join("hang.txt").display()
        )
    }

    /// `hang.txt`.
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "SR-O1 hang capture [{}]: still running {} ms after WM_CLOSE (launch +{} ms), captured in {} ms",
            self.label, self.since_close_ms, self.at_ms, self.took_ms
        );
        let _ = writeln!(s, "processes (CPU = user + kernel time used in a {} ms sample):", CPU_SAMPLE.as_millis());
        for p in &self.procs {
            let dump = match &p.dump {
                Ok((n, b)) => format!("{n} ({b} bytes)"),
                Err(e) => format!("no dump: {e}"),
            };
            let _ = writeln!(
                s,
                "  pid {} (parent {}) {} {}: {} thread(s), CPU {}; {}",
                p.pid,
                p.ppid,
                p.image,
                p.kind,
                p.threads,
                p.cpu_ms.map(|c| format!("{c} ms")).unwrap_or_else(|| "?".to_string()),
                dump
            );
            let _ = writeln!(s, "    process: {}; after the dumps: {}", p.status, p.status_end);
            for l in &p.thread_states {
                let _ = writeln!(s, "    threads: {l}");
            }
        }
        let _ = writeln!(
            s,
            "sessionCheckpoints.json: {}",
            match &self.checkpoints {
                Ok(c) => c.join(", "),
                Err(e) => e.clone(),
            }
        );
        let _ = writeln!(s, "top-level windows ({}):", self.windows.len());
        for w in &self.windows {
            let _ = writeln!(s, "  {w}");
        }
        let _ = writeln!(s, "shutdown warnings in the console ({}):", self.shutdown_lines.len());
        for l in &self.shutdown_lines {
            let _ = writeln!(s, "  {l}");
        }
        let _ = writeln!(s, "console tail:");
        for l in &self.console_tail {
            let _ = writeln!(s, "  {l}");
        }
        let _ = writeln!(
            s,
            "read a dump: cdb -z <dmp> -y \"srv*<cache>*https://symbols.mozilla.org/;srv*<cache>*https://msdl.microsoft.com/download/symbols\" \
             -c \"~*kn 40; q\" (the shutdown phase: dd xul!sShutdownSteps L14, pairs of phase / ticks)"
        );
        s
    }
}

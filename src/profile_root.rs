//! SR-E2 `--profile-root <DIR>` / `--fill-profile <BYTES|free=BYTES>`: a
//! `--session-seq` run's profile on another (small) volume, e.g. `Y:`,
//! optionally filled after the seed so that
//! the launches run out of space in the profile.
//!
//! The profile lives in `<DIR>\<run>\ffprofile` while the run lasts (the
//! seed launch included, before any filler); the console files stay in
//! `work\<run>\` (`session_launch::set_console_dir`: on a full volume they
//! would lose the very write errors under test), as do the `step<N>\`
//! copies and every record. At the end (also after an error) the filler is
//! deleted and the profile moved (same volume) or copied back into
//! `work\<run>\` (`updater::bring_dir_home`, shared with `--install-root`),
//! `<DIR>\<run>\` removed, and `profile-root.txt` written: the volume, the
//! filler, the free space at each point, and how the profile came home.
//!
//! SR6b-run: a step's own filler level (`StepFill`, the `--session-seq` step
//! mods `+free=<BYTES>` / `+hold=<BYTES>` / `+unfill`), applied just before
//! the launch's spawn (`session_launch::set_pre_spawn`, so the harness's own
//! pre-launch edits never meet a full volume). `+hold` also starts a `Hold`
//! thread that keeps the free space at the target while the launch runs: it
//! grows the filler when Firefox frees space (e.g. the startup cache purged
//! at a build change) and shrinks it when Firefox writes, so each write burst
//! gets at most the target: a single write call larger than the target
//! fails (an `IOUtils` session write, a `CopyFileEx` that sizes its
//! destination first); a file written in smaller calls (`prefs.js`'s 4 KB
//! buffered stream, SQLite pages) may get through call by call when the
//! thread keeps up, and a smaller write fails when another took the space
//! first (bursts, e.g. at shutdown).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::updater::{self, mb};

/// The filler beside the profile (never copied back).
pub const PROFILE_FILLER: &str = "fill-profile.filler";

/// `--fill-profile`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillProfile {
    /// `<BYTES>`: a filler of that size.
    Filler(u64),
    /// `free=<BYTES>`: a filler that leaves that much free space.
    Free(u64),
}

impl FillProfile {
    /// `BYTES` or `free=BYTES` (K/M/G suffixes, 1024-based), via `parse_bytes`.
    pub fn parse(v: &str, parse_bytes: impl Fn(&str) -> Option<i64>) -> Result<FillProfile, String> {
        let (free, body) = match v.strip_prefix("free=") {
            Some(b) => (true, b),
            None => (false, v),
        };
        let n = parse_bytes(body)
            .filter(|n| *n >= 0)
            .ok_or_else(|| format!("bad --fill-profile: {v} (BYTES or free=BYTES, K/M/G suffix)"))? as u64;
        Ok(if free { FillProfile::Free(n) } else { FillProfile::Filler(n) })
    }

    pub fn label(&self) -> String {
        match self {
            FillProfile::Filler(n) => format!("filler of {} ({n} bytes)", mb(*n)),
            FillProfile::Free(n) => format!("free={} ({n} bytes left)", mb(*n)),
        }
    }
}

/// `--profile-root` (canonical, outside `work\`) and `--fill-profile`.
#[derive(Clone, Debug)]
pub struct ProfileRootSpec {
    pub root: PathBuf,
    pub fill: Option<FillProfile>,
}

/// A run's profile on the `--profile-root` volume.
pub struct ProfileVolume {
    pub spec: ProfileRootSpec,
    /// `<root>\<run>`.
    pub parent: PathBuf,
    pub volume: String,
    pub cluster: u64,
    /// (point, free bytes), in order.
    pub points: Vec<(String, u64)>,
    /// The filler's size, once planted.
    pub filler: Option<u64>,
    pub notes: Vec<String>,
    /// How the profile came home (`bring_home`).
    pub home: Option<Result<String, String>>,
}

impl ProfileVolume {
    /// `<root>\<run>` created (a leftover of an interrupted run removed first).
    pub fn prepare(spec: &ProfileRootSpec, run: &str) -> Result<ProfileVolume, String> {
        let parent = spec.root.join(run);
        let mut notes = Vec::new();
        if parent.exists() {
            updater::remove_tree_retry(&parent)?;
            notes.push(format!("removed a leftover {} (an interrupted run)", parent.display()));
        }
        fs::create_dir_all(&parent).map_err(|e| format!("--profile-root: create {}: {e}", parent.display()))?;
        let (free, cluster, volume) = updater::volume_space(&parent)?;
        Ok(ProfileVolume {
            spec: spec.clone(),
            parent,
            volume,
            cluster,
            points: vec![("before the seed".to_string(), free)],
            filler: None,
            notes,
            home: None,
        })
    }

    pub fn profile(&self) -> PathBuf {
        self.parent.join("ffprofile")
    }

    /// Record the free space now, as `point`; returns it (0 if unreadable).
    pub fn point(&mut self, point: &str) -> u64 {
        let free = updater::volume_space(&self.parent).map(|(f, _, _)| f).unwrap_or(0);
        self.points.push((point.to_string(), free));
        free
    }

    /// `--fill-profile`: the filler, after the seed. Returns the report line.
    pub fn plant(&mut self) -> Result<Option<String>, String> {
        let Some(fill) = self.spec.fill else { return Ok(None) };
        let free = self.point("after the seed, before the filler");
        let size = match fill {
            FillProfile::Filler(n) => n,
            FillProfile::Free(left) => {
                if free < left {
                    return Err(format!(
                        "--fill-profile {}: only {} ({free} bytes) free on {} after the seed",
                        fill.label(),
                        mb(free),
                        self.volume
                    ));
                }
                (free - left) / self.cluster * self.cluster
            }
        };
        let path = self.parent.join(PROFILE_FILLER);
        let f = fs::File::create(&path).map_err(|e| format!("--fill-profile: create {}: {e}", path.display()))?;
        f.set_len(size).map_err(|e| format!("--fill-profile: extend {} to {size} bytes: {e}", path.display()))?;
        drop(f);
        self.filler = Some(size);
        let after = self.point("after the filler");
        Ok(Some(format!(
            "  fill-profile ({}): {PROFILE_FILLER} of {} ({size} bytes) beside the profile, free space left {} ({after} bytes)\n",
            fill.label(),
            mb(size),
            mb(after)
        )))
    }

    /// Delete the filler, move / copy `<root>\<run>\` into `dir`, remove it.
    /// Returns the report line; the result is kept for `render`.
    pub fn bring_home(&mut self, dir: &Path) -> String {
        let r = updater::bring_dir_home(&self.parent, dir, PROFILE_FILLER, "--profile-root");
        let line = match &r {
            Ok(how) => format!("profile-root: {how} back from {} (now removed)\n", self.parent.display()),
            Err(e) => format!("profile-root: NOT brought home from {}: {e}\n", self.parent.display()),
        };
        self.home = Some(r);
        line
    }

    /// `profile-root.txt`.
    pub fn render(&self) -> String {
        let mut s = String::from("SR-E2 --profile-root\n");
        let _ = writeln!(s, "root: {}", self.spec.root.display());
        let _ = writeln!(s, "profile: {} (while the run lasted)", self.profile().display());
        let _ = writeln!(s, "volume: {} (cluster {} bytes)", self.volume, self.cluster);
        let _ = writeln!(
            s,
            "fill-profile: {}",
            match (&self.spec.fill, self.filler) {
                (None, _) => "none".to_string(),
                (Some(f), Some(n)) => format!("{} -> {PROFILE_FILLER} of {} ({n} bytes)", f.label(), mb(n)),
                (Some(f), None) => format!("{} -> not planted", f.label()),
            }
        );
        s.push_str("free space on the volume:\n");
        for (p, free) in &self.points {
            let _ = writeln!(s, "  {p:<44} {:>10} ({free} bytes)", mb(*free));
        }
        for n in &self.notes {
            let _ = writeln!(s, "note: {n}");
        }
        let _ = writeln!(
            s,
            "home: {}",
            match &self.home {
                None => "not yet".to_string(),
                Some(Ok(how)) => format!("{how} back from {} (now removed)", self.parent.display()),
                Some(Err(e)) => format!("NOT brought home: {e}"),
            }
        );
        s
    }
}

/// SR6b-run: a `--session-seq` step's filler level (step mods, `--profile-root` only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepFill {
    /// `+free=<BYTES>`: the filler resized (created) so that BYTES are free at the spawn.
    Free(u64),
    /// `+hold=<BYTES>`: the same, then kept at BYTES while the launch runs (`Hold`).
    Hold(u64),
    /// `+unfill`: the filler deleted before the launch (the space back).
    Unfill,
}

impl StepFill {
    pub fn label(&self) -> String {
        match self {
            StepFill::Free(n) => format!("free={n}"),
            StepFill::Hold(n) => format!("hold={n}"),
            StepFill::Unfill => "unfill".to_string(),
        }
    }
}

/// `<parent>\fill-profile.filler`'s size (0 if absent).
fn filler_len(parent: &Path) -> u64 {
    fs::metadata(parent.join(PROFILE_FILLER)).map(|m| m.len()).unwrap_or(0)
}

/// Resize (or create) `<parent>\fill-profile.filler` so that at least
/// `left` bytes (cluster-rounded down) are free. Returns (filler size, free after).
pub fn set_free(parent: &Path, cluster: u64, left: u64) -> Result<(u64, u64), String> {
    let path = parent.join(PROFILE_FILLER);
    let (free, _, volume) = updater::volume_space(parent)?;
    let cur = filler_len(parent);
    let size = if free >= left {
        cur + (free - left) / cluster * cluster
    } else {
        let need = updater::round_up(left - free, cluster);
        if need > cur {
            return Err(format!(
                "free={left}: only {free} bytes free on {volume} with a filler of {cur} bytes (the profile itself uses the rest)"
            ));
        }
        cur - need
    };
    let f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    f.set_len(size).map_err(|e| format!("resize {} to {size} bytes: {e}", path.display()))?;
    drop(f);
    let after = updater::volume_space(parent).map(|(f, _, _)| f).unwrap_or(0);
    Ok((size, after))
}

/// `+unfill`: the filler deleted. Returns its size (0 if there was none).
pub fn unfill(parent: &Path) -> Result<u64, String> {
    let path = parent.join(PROFILE_FILLER);
    let cur = filler_len(parent);
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("delete {}: {e}", path.display()))?;
    }
    Ok(cur)
}

/// What a `Hold` did.
#[derive(Clone, Debug, Default)]
pub struct HoldStats {
    pub target: u64,
    pub polls: u64,
    pub ms: u64,
    pub min_free: u64,
    pub max_free: u64,
    /// Polls that saw the free space below / above the target.
    pub below: u64,
    pub above: u64,
    /// Filler grown (Firefox freed space) / shrunk (Firefox wrote).
    pub grows: u64,
    pub grown: u64,
    pub shrinks: u64,
    pub shrunk: u64,
    /// Polls below the target with the filler already at 0.
    pub starved: u64,
    pub filler_start: u64,
    pub filler_end: u64,
    pub errors: Vec<String>,
}

impl HoldStats {
    pub fn render(&self) -> String {
        let mut s = format!(
            "  hold {} bytes ({:.1} s, {} polls): free min {} max {} bytes, below the target in {} polls, above in {}; \
filler {} -> {} bytes, shrunk {} times (-{} bytes: Firefox wrote), grown {} times (+{} bytes: Firefox freed){}\n",
            self.target,
            self.ms as f64 / 1000.0,
            self.polls,
            self.min_free,
            self.max_free,
            self.below,
            self.above,
            self.filler_start,
            self.filler_end,
            self.shrinks,
            self.shrunk,
            self.grows,
            self.grown,
            if self.starved > 0 { format!(", STARVED (filler at 0) in {} polls", self.starved) } else { String::new() }
        );
        for e in self.errors.iter().take(5) {
            let _ = writeln!(s, "    hold error: {e}");
        }
        if self.errors.len() > 5 {
            let _ = writeln!(s, "    ... {} more hold errors", self.errors.len() - 5);
        }
        s
    }
}

/// `+hold=<BYTES>`: a thread keeping `parent`'s volume at `target` free bytes
/// by resizing the filler (created by `set_free` first) until `finish`.
pub struct Hold {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<HoldStats>>,
}

impl Hold {
    pub fn start(parent: &Path, cluster: u64, target: u64) -> Result<Hold, String> {
        use std::os::windows::ffi::OsStrExt;
        let path = parent.join(PROFILE_FILLER);
        let file = fs::OpenOptions::new().write(true).open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let wide: Vec<u16> = parent.as_os_str().encode_wide().chain(Some(0)).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let join = std::thread::spawn(move || {
            use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
            let free_now = || {
                let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
                if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
                    None
                } else {
                    Some(avail)
                }
            };
            let mut len = file.metadata().map(|m| m.len()).unwrap_or(0);
            let mut st = HoldStats { target, min_free: u64::MAX, filler_start: len, ..HoldStats::default() };
            let start = Instant::now();
            while !stop2.load(Ordering::Relaxed) {
                st.polls += 1;
                let Some(free) = free_now() else {
                    if st.errors.len() < 50 {
                        st.errors.push(format!("GetDiskFreeSpaceExW: {}", std::io::Error::last_os_error()));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                st.min_free = st.min_free.min(free);
                st.max_free = st.max_free.max(free);
                if free > target {
                    st.above += 1;
                    let d = (free - target) / cluster * cluster;
                    if d > 0 {
                        match file.set_len(len + d) {
                            Ok(()) => {
                                len += d;
                                st.grows += 1;
                                st.grown += d;
                            }
                            Err(e) => {
                                if st.errors.len() < 50 {
                                    st.errors.push(format!("grow by {d}: {e}"));
                                }
                            }
                        }
                    }
                } else if free < target {
                    st.below += 1;
                    let d = updater::round_up(target - free, cluster).min(len);
                    if d == 0 {
                        st.starved += 1;
                    } else {
                        match file.set_len(len - d) {
                            Ok(()) => {
                                len -= d;
                                st.shrinks += 1;
                                st.shrunk += d;
                            }
                            Err(e) => {
                                if st.errors.len() < 50 {
                                    st.errors.push(format!("shrink by {d}: {e}"));
                                }
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            st.ms = start.elapsed().as_millis() as u64;
            st.filler_end = len;
            if st.min_free == u64::MAX {
                st.min_free = 0;
            }
            st
        });
        Ok(Hold { stop, join: Some(join) })
    }

    pub fn finish(mut self) -> HoldStats {
        self.stop.store(true, Ordering::Relaxed);
        self.join.take().and_then(|j| j.join().ok()).unwrap_or_default()
    }
}

/// Console lines that look like a failed write (disk full): IOUtils / NSS /
/// SessionWriter exceptions, `NS_ERROR_FILE_NO_DEVICE_SPACE`, "not enough
/// space", ... Case-insensitive, trimmed.
pub fn write_failure_lines(console: &str) -> Vec<String> {
    const PATTERNS: &[&str] = &[
        "no_device_space",
        "disk_full",
        "disk full",
        "disk is full",
        "not enough space",
        "no space",
        "0x80520010",
        "os error 112",
        "caught exception",
        "could not write",
        "couldn't write",
        "could not save",
        "failed to write",
        "failed to save",
        "unable to write",
        "write failed",
        "operationerror",
    ];
    console
        .lines()
        .filter(|l| {
            let lower = l.to_ascii_lowercase();
            PATTERNS.iter().any(|p| lower.contains(p))
        })
        .map(|l| l.trim().to_string())
        .collect()
}

/// A step's write-failure section for `session-status.txt` (at most `max`
/// lines shown, the count always).
pub fn render_write_failures(console: &Path, max: usize) -> String {
    let text = fs::read(console).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let lines = write_failure_lines(&text);
    let mut s = format!("  write failures in the console ({}): {} line(s)\n", console.display(), lines.len());
    for l in lines.iter().take(max) {
        let _ = writeln!(s, "    {l}");
    }
    if lines.len() > max {
        let _ = writeln!(s, "    ... {} more", lines.len() - max);
    }
    s
}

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

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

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

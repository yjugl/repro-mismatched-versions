//! SR-D1: seeded profiles in the sweep (`--seed-session` without
//! `--session-seq`), session relaunches (`--session-relaunch`) and the SR6
//! `prefs.js` checks, all recorded in each snapshot's `session-status.txt`.
//!
//! Seed: once `install\` is staged (FROM) and `ffprofile/` created, before
//! any failure trigger is planted and before the updater starts, the attempt's
//! `install\firefox.exe` seeds `ffprofile/` (`session_seq::seed_profile`:
//! prefs.js with `browser.startup.page`, FROM's milestone prefs, N marker
//! URLs, a visible clean exit). `install\` is listed before and after (sizes,
//! mtimes: the seed must not change it) and classified by the caller.
//! SR-E1 `--seed-from`: `ffprofile/` is a copy of an earlier run's profile
//! instead (`session_seq::carry_seed`), so an attempt continues on the
//! profile an earlier round left (its stamp, upgrade backups, prefs).
//!
//! Points: the profile's session report and `prefs.js` checks right after
//! the seed (`session-seed/` copy), right after the updater (what the stray
//! and the callback wrote), after a `--chain` and after the
//! `--relaunch-check` relaunch, and after each session relaunch.
//!
//! Session relaunches: `ffprofile/` copied to `ffprofile-session-<kind>/`,
//! then `tree` (the attempt's `install\`) or a copy of the TO / FROM
//! reference tree in `<run>/repair-<kind>/` (the user's repair, deleted
//! afterwards) launched visible with no URL and exited clean; `from` with
//! `--allow-downgrade` when the copy is AHEAD of FROM.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::mar::read_ini_value;
use crate::profile::{self, Stamp};
use crate::session::{self, ExpectedSeed, PrefsFile, ProfileSessions};
use crate::session_launch::{self, SessionExit, SessionLaunch};
use crate::session_seq::{copy_session_files, seed_from_source, seeded_page, write_seed_records, SeedInfo, SeedSource, StepVerdict};
use crate::updater;

const PAGE_PREF: &str = "browser.startup.page";

/// Why every seeded attempt's profile verdict is at least NOT-AHEAD.
pub const SEEDED_STAMP_NOTE: &str = "a seeded ffprofile/ always has FROM's stamp (the seed launched FROM on it), \
so NO-STAMP becomes NOT-AHEAD for these runs";

/// `--session-relaunch` kinds: the attempt's `install\`, or a copy of the
/// TO / FROM reference tree (the user's repair).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelaunchKind {
    Tree,
    To,
    From,
}

impl RelaunchKind {
    pub fn label(self) -> &'static str {
        match self {
            RelaunchKind::Tree => "tree",
            RelaunchKind::To => "to",
            RelaunchKind::From => "from",
        }
    }

    /// `tree|to|from|all`, comma-separated; run in the order tree, to, from.
    pub fn parse_list(v: &str) -> Result<Vec<RelaunchKind>, String> {
        let all = [RelaunchKind::Tree, RelaunchKind::To, RelaunchKind::From];
        let mut set = Vec::new();
        for k in v.split(',').map(str::trim).filter(|k| !k.is_empty()) {
            match k {
                "tree" => set.push(RelaunchKind::Tree),
                "to" => set.push(RelaunchKind::To),
                "from" => set.push(RelaunchKind::From),
                "all" => set.extend(all),
                _ => return Err(format!("unknown kind '{k}' (tree, to, from, all)")),
            }
        }
        if set.is_empty() {
            return Err("at least one of tree, to, from, all".to_string());
        }
        Ok(all.into_iter().filter(|k| set.contains(k)).collect())
    }
}

type Listing = BTreeMap<String, (u64, Option<SystemTime>)>;

/// Every file of `dir` (relative path -> size, mtime).
fn tree_listing(dir: &Path) -> Result<Listing, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Listing) -> Result<(), String> {
        for e in fs::read_dir(dir).map_err(|e| format!("list {}: {e}", dir.display()))?.flatten() {
            let p = e.path();
            let m = fs::symlink_metadata(&p).map_err(|e| format!("stat {}: {e}", p.display()))?;
            if m.is_dir() {
                walk(root, &p, out)?;
            } else {
                let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                out.insert(rel, (m.len(), m.modified().ok()));
            }
        }
        Ok(())
    }
    let mut out = Listing::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

/// The seed of one sweep attempt.
pub struct SweepSeed {
    pub info: SeedInfo,
    /// Files in `install\` before the seed.
    pub files: usize,
    /// Files the seed launch added, removed or changed (size or mtime) in
    /// `install\`; empty = untouched.
    pub tree_changes: Vec<String>,
    /// The content classifier on `install\` after the seed (set by the
    /// caller): (at FROM, what it found).
    pub at_from: Option<(bool, String)>,
    /// When the seed launch had ended (later marker hits are the update's).
    pub done: Instant,
}

impl SweepSeed {
    pub fn tree_ok(&self) -> bool {
        self.tree_changes.is_empty() && self.at_from.as_ref().is_none_or(|(ok, _)| *ok)
    }

    fn render_tree(&self) -> String {
        let mut s = String::new();
        if self.tree_changes.is_empty() {
            let _ = writeln!(s, "install\\ after the seed: unchanged ({} files, same sizes and mtimes)", self.files);
        } else {
            let _ = writeln!(s, "install\\ after the seed: CHANGED ({} of {} files):", self.tree_changes.len(), self.files);
            for c in &self.tree_changes {
                let _ = writeln!(s, "  {c}");
            }
        }
        if let Some((ok, what)) = &self.at_from {
            let _ = writeln!(s, "install\\ content after the seed: {} ({what})", if *ok { "at FROM" } else { "NOT AT FROM" });
        }
        s
    }
}

/// Seed `profile` (`<run>/ffprofile`) with the attempt's `install` (FROM),
/// or (SR-E1 `--seed-from`) replace it by a copy of an earlier run's profile;
/// `install\` listed before and after. Writes `<run>/session-seed.txt` (and
/// `seed-from.txt` for a carried seed) and copies the seeded session files to
/// `<run>/session-seed/`.
pub fn seed_attempt(install: &Path, profile: &Path, source: &SeedSource, from_label: &str) -> Result<SweepSeed, String> {
    let run_dir = profile.parent().ok_or_else(|| format!("{}: no parent", profile.display()))?;
    let run = run_dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let before = tree_listing(install)?;
    match source {
        SeedSource::Fresh(spec) => {
            println!("    seed: FROM visible on ffprofile/ with {} marker URL(s), exit {} ...", spec.n, spec.exit.label())
        }
        SeedSource::From(src) => println!("    seed: ffprofile/ = a copy of {} (--seed-from) ...", src.display()),
    }
    let info = seed_from_source(source, install, profile, &run, from_label)?;
    let done = Instant::now();
    let after = tree_listing(install)?;
    let mut tree_changes = Vec::new();
    for (rel, meta) in &before {
        match after.get(rel) {
            None => tree_changes.push(format!("removed: {rel}")),
            Some(m) if m != meta => tree_changes.push(format!("changed: {rel} ({} -> {} bytes)", meta.0, m.0)),
            Some(_) => {}
        }
    }
    for rel in after.keys().filter(|r| !before.contains_key(*r)) {
        tree_changes.push(format!("added: {rel}"));
    }
    write_seed_records(&info, run_dir)?;
    copy_session_files(profile, &run_dir.join("session-seed"))?;
    if let Some(c) = info.carried() {
        for w in &c.warnings {
            println!("    seed: WARNING: {w}");
        }
    }
    println!(
        "    seed: {} ({}); install\\ {}",
        if info.ok() { "OK" } else { "FAILED" },
        info.summary(),
        if tree_changes.is_empty() { "unchanged".to_string() } else { format!("CHANGED ({} files)", tree_changes.len()) }
    );
    Ok(SweepSeed { info, files: before.len(), tree_changes, at_from: None, done })
}

/// A profile at one point of a seeded attempt: the SR6 `prefs.js` checks and
/// the session report.
pub struct SessionPoint {
    pub label: String,
    /// The profile directory, relative to the run directory.
    pub profile: String,
    pub prefs: PrefsFile,
    pub invalid_prefs: bool,
    /// The point this one's `prefs.js` size is compared with: (label, size).
    pub prev: Option<(String, u64)>,
    /// The seeded `browser.startup.page`.
    pub page: i64,
    pub stamp: Option<Stamp>,
    pub pick: String,
    pub on_disk: String,
    pub upgrades: String,
    pub report: String,
}

impl SessionPoint {
    fn read(label: &str, run_dir: &Path, rel: &str, expected: &ExpectedSeed, page: i64, prev: Option<&SessionPoint>) -> SessionPoint {
        let dir = run_dir.join(rel);
        let ps = ProfileSessions::read(&dir);
        let upgrades: Vec<String> = ps.files.iter().filter_map(|f| f.upgrade_id()).map(str::to_string).collect();
        SessionPoint {
            label: label.to_string(),
            profile: rel.to_string(),
            prefs: ps.prefs.clone(),
            invalid_prefs: ps.invalid_prefs,
            prev: prev.map(|p| (p.label.clone(), p.prefs.size)),
            page,
            stamp: Stamp::read(&dir),
            pick: ps.load_pick().map_or("none".to_string(), |f| f.key.clone()),
            on_disk: ps.verdict(expected).to_string(),
            upgrades: if upgrades.is_empty() { "none".to_string() } else { upgrades.join(" ") },
            report: ps.report(expected),
        }
    }

    /// `browser.startup.page` in `prefs.js` differs from the seeded value
    /// (unset = the default, 1).
    pub fn page_changed(&self) -> bool {
        match self.prefs.raw(PAGE_PREF).map(str::trim) {
            Some(v) => v != self.page.to_string(),
            None => self.page != 1,
        }
    }

    pub fn shrank(&self) -> bool {
        self.prev.as_ref().is_some_and(|(_, size)| self.prefs.exists && self.prefs.size < *size)
    }

    pub fn flags(&self) -> String {
        let mut f = Vec::new();
        if !self.prefs.exists {
            f.push("PREFS.JS-ABSENT".to_string());
        }
        if self.page_changed() {
            f.push(format!("PAGE-CHANGED(seeded {})", self.page));
        }
        if self.shrank() {
            f.push("PREFS.JS-SHRANK".to_string());
        }
        if self.invalid_prefs {
            f.push("Invalidprefs.js".to_string());
        }
        if f.is_empty() {
            "-".to_string()
        } else {
            f.join(",")
        }
    }

    fn prefs_line(&self) -> String {
        let delta = match &self.prev {
            Some((l, size)) if self.prefs.exists => format!(" ({:+} vs {l})", self.prefs.size as i64 - *size as i64),
            _ => String::new(),
        };
        let vals: Vec<String> =
            session::SESSION_PREFS.iter().map(|p| format!("{p}={}", self.prefs.raw(p).unwrap_or("(unset)"))).collect();
        format!(
            "prefs.js: {}{delta}; {}; Invalidprefs.js {}; flags: {}",
            if self.prefs.exists { format!("{} bytes", self.prefs.size) } else { "absent".to_string() },
            vals.join(", "),
            if self.invalid_prefs { "PRESENT" } else { "absent" },
            self.flags()
        )
    }

    fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "[{}] {}/", self.label, self.profile);
        let _ = writeln!(s, "  {}", self.prefs_line());
        let _ = writeln!(s, "  stamp: {}", self.stamp.as_ref().map_or("(none)".to_string(), |s| s.to_string()));
        let _ = writeln!(s, "  upgrade backups: {}", self.upgrades);
        for l in self.report.lines() {
            let _ = writeln!(s, "  {l}");
        }
        s
    }
}

/// One `--session-relaunch`.
pub struct SessionRelaunch {
    pub kind: RelaunchKind,
    /// The tree launched (the attempt's `install\` or `<run>/repair-<kind>/`).
    pub install: PathBuf,
    pub allow_downgrade: bool,
    /// `compatibility.ini` `LastPlatformDir` before / after the launch.
    pub platform_dir: (Option<String>, Option<String>),
    /// `startupCache\`: (files written by the launch, files after it).
    pub startup_cache: (usize, usize),
    /// SR-O9 `--session-relaunch-purge`: `MOZ_PURGE_CACHES=1` for this launch.
    pub purge: bool,
    pub launch: Option<SessionLaunch>,
    pub verdict: StepVerdict,
    pub point: SessionPoint,
    /// Deleting the repair copy afterwards (`to` / `from`).
    pub repair_removed: Option<Result<(), String>>,
}

impl SessionRelaunch {
    /// SR-O9: `CachePurge::short`, `-` if not launched.
    fn cache(&self) -> &'static str {
        self.launch.as_ref().map_or("-", |l| l.cache.short())
    }

    fn hits(&self) -> String {
        self.launch.as_ref().map_or("-".to_string(), |l| {
            let (g, o) = l.hit_count();
            format!("{g}/{o}")
        })
    }

    fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "[session relaunch {}] {} on {}/ (a copy of ffprofile/), visible, exit clean{}{}: {}",
            self.kind.label(),
            self.install.display(),
            self.point.profile,
            if self.allow_downgrade { ", --allow-downgrade (the copy is AHEAD of FROM)" } else { "" },
            if self.purge { ", MOZ_PURGE_CACHES=1 (--session-relaunch-purge)" } else { "" },
            self.verdict.text()
        );
        let d = |v: &Option<String>| v.clone().unwrap_or_else(|| "(none)".to_string());
        let moved = self.platform_dir.0 != self.platform_dir.1;
        let _ = writeln!(
            s,
            "  compatibility.ini LastPlatformDir: {} -> {}{}",
            d(&self.platform_dir.0),
            d(&self.platform_dir.1),
            if moved { " (another install path: Firefox invalidates the startup cache)" } else { " (same install path)" }
        );
        let _ = writeln!(
            s,
            "  startupCache\\: {} file(s) written by the launch, {} after it",
            self.startup_cache.0, self.startup_cache.1
        );
        if let Some(l) = &self.launch {
            for line in l.render().lines() {
                let _ = writeln!(s, "  {line}");
            }
        }
        match &self.repair_removed {
            Some(Ok(())) => {
                let _ = writeln!(s, "  repair copy deleted afterwards");
            }
            Some(Err(e)) => {
                let _ = writeln!(s, "  warning: repair copy not deleted: {e}");
            }
            None => {}
        }
        s.push_str(&self.point.render());
        s
    }
}

/// `startupCache\` of a profile: (files with an mtime at or after `since`, files).
fn startup_cache_files(profile: &Path, since: SystemTime) -> (usize, usize) {
    let Ok(rd) = fs::read_dir(profile.join("startupCache")) else { return (0, 0) };
    let (mut written, mut n) = (0, 0);
    for m in rd.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()) {
        n += 1;
        if m.modified().is_ok_and(|t| t >= since) {
            written += 1;
        }
    }
    (written, n)
}

/// A seeded sweep attempt's session records (`session-status.txt`).
pub struct SweepSession {
    pub seed: SweepSeed,
    pub expected: ExpectedSeed,
    /// Seed marker requests after the seed, up to the last point (the stray,
    /// the callback, a `--chain` TO launch, the `--relaunch-check`
    /// relaunch): (ms after the seed, path, owner).
    pub update_hits: Vec<(u64, String, String)>,
    pub points: Vec<SessionPoint>,
    pub relaunches: Vec<SessionRelaunch>,
    /// SR-D2 (`--stray-exit kill-after-write|close`): the pause stray's
    /// session, (summary line, full record).
    pub stray: Option<(String, String)>,
    /// SR-O3 (`--callback-profile same`): the updater's callback on
    /// `ffprofile/`, (verdict, full record), set before the "after the
    /// updater" point (which then shows what the callback wrote).
    pub callback: Option<(String, String)>,
    /// SR-O12 `--callback-visible`: the callback's (verdict label, hits,
    /// startup cache), shown on the "after the updater" summary row.
    pub callback_row: Option<(String, String, String)>,
    page: i64,
}

impl SweepSession {
    /// Starts with the "seed" point, read from `<run>/session-seed/`.
    pub fn new(seed: SweepSeed, run_dir: &Path) -> SweepSession {
        let expected = ExpectedSeed { source: "the attempt's session-seed.txt".to_string(), ..seed.info.expected() };
        let page = seeded_page(&seed.info.prefs_js).unwrap_or(3);
        let seed_point = SessionPoint::read("seed", run_dir, "session-seed", &expected, page, None);
        SweepSession { seed, expected, update_hits: Vec::new(), points: vec![seed_point], relaunches: Vec::new(), stray: None, callback: None, callback_row: None, page }
    }

    /// The profile-verdict note: a fresh seed stamps FROM; a carried profile
    /// keeps the stamp its earlier run left (SR-E1).
    fn stamp_note(&self) -> String {
        match self.seed.info.carried() {
            None => SEEDED_STAMP_NOTE.to_string(),
            Some(c) => format!(
                "a carried ffprofile/ (--seed-from) starts with its earlier run's stamp, {}, not FROM's, so its \
verdict is NOT-AHEAD or AHEAD from the start (never NO-STAMP)",
                c.stamp.as_ref().map_or("(none)".to_string(), |s| s.to_string())
            ),
        }
    }

    /// SR-D2: the pause stray's session, and a point on its copy of the
    /// profile's session files (`<run>/session-after-stray/`, taken while
    /// the updater was still suspended).
    pub fn stray_point(&mut self, stray: &crate::stray_session::StraySession, run_dir: &Path) {
        self.stray = Some((stray.summary(), stray.render()));
        if run_dir.join("session-after-stray").is_dir() {
            let p = SessionPoint::read(
                "after the stray (updater suspended)",
                run_dir,
                "session-after-stray",
                &self.expected,
                self.page,
                self.points.last(),
            );
            self.points.push(p);
        }
    }

    /// A point on `ffprofile/` (and the seed's marker hits so far).
    pub fn point(&mut self, label: &str, run_dir: &Path) {
        // The seed's run (a carried seed's URLs name the original run).
        let prefix = self.seed.info.path_prefix();
        self.update_hits = updater::marker_hits(&prefix, self.seed.done)
            .into_iter()
            .map(|h| (h.at.saturating_duration_since(self.seed.done).as_millis() as u64, h.path, h.owner))
            .collect();
        let p = SessionPoint::read(label, run_dir, "ffprofile", &self.expected, self.page, self.points.last());
        self.points.push(p);
    }

    /// `--session-relaunch <kind>`: `ffprofile/` copied to
    /// `ffprofile-session-<kind>/`, the tree launched visible on it with no
    /// URL, exited clean (module doc).
    #[allow(clippy::too_many_arguments)]
    fn relaunch(
        &self,
        run_dir: &Path,
        kind: RelaunchKind,
        install: &Path,
        from_base: &Path,
        to_base: &Path,
        from_stamp: &Stamp,
        purge: bool,
    ) -> Result<SessionRelaunch, String> {
        let rel = format!("ffprofile-session-{}", kind.label());
        let prof = run_dir.join(&rel);
        updater::remove_tree_retry(&prof)?;
        updater::copy_profile(&run_dir.join("ffprofile"), &prof)?;
        let (tree, repair) = match kind {
            RelaunchKind::Tree => (install.to_path_buf(), false),
            RelaunchKind::To | RelaunchKind::From => {
                let dir = run_dir.join(format!("repair-{}", kind.label()));
                updater::remove_tree_retry(&dir)?;
                updater::copy_tree(if kind == RelaunchKind::To { to_base } else { from_base }, &dir)?;
                (dir, true)
            }
        };
        let allow_downgrade = kind == RelaunchKind::From
            && Stamp::read(&prof).is_some_and(|s| profile::major(&s.version) > profile::major(&from_stamp.version));
        let platform_dir = |p: &Path| read_ini_value(&p.join("compatibility.ini"), "Compatibility", "LastPlatformDir");
        let pd_before = platform_dir(&prof);
        let extra: Vec<&str> = if allow_downgrade { vec!["--allow-downgrade"] } else { Vec::new() };
        println!("    session relaunch {}: {} on {rel}/ (visible) ...", kind.label(), tree.display());
        let start = SystemTime::now();
        let (launch, verdict) = if !tree.join("firefox.exe").exists() {
            (None, StepVerdict::NoExe)
        } else {
            let label = format!("session-{}", kind.label());
            if purge {
                session_launch::set_purge_next();
            }
            match session_launch::session_launch(&tree, &prof, &[], &self.seed.info.urls, SessionExit::Clean, true, &label, &extra, None) {
                Ok(r) => {
                    let v = StepVerdict::of(&r);
                    (Some(r), v)
                }
                Err(e) => (None, StepVerdict::NotRun(e)),
            }
        };
        let startup_cache = startup_cache_files(&prof, start);
        let pd_after = platform_dir(&prof);
        let repair_removed = repair.then(|| updater::remove_tree_retry(&tree));
        let label = format!("after session relaunch {}", kind.label());
        let point = SessionPoint::read(&label, run_dir, &rel, &self.expected, self.page, self.points.last());
        println!("    session relaunch {}: {}", kind.label(), verdict.text());
        Ok(SessionRelaunch {
            kind,
            install: tree,
            allow_downgrade,
            platform_dir: (pd_before, pd_after),
            startup_cache,
            purge,
            launch,
            verdict,
            point,
            repair_removed,
        })
    }

    /// Every `--session-relaunch`, each on a copy of `ffprofile/` as the last
    /// point left it. SR-O9 `purge` (`--session-relaunch-purge`): each with
    /// `MOZ_PURGE_CACHES=1`.
    #[allow(clippy::too_many_arguments)]
    pub fn relaunch_all(
        &mut self,
        run_dir: &Path,
        kinds: &[RelaunchKind],
        install: &Path,
        from_base: &Path,
        to_base: &Path,
        from_stamp: &Stamp,
        purge: bool,
    ) -> Result<(), String> {
        for &k in kinds {
            let r = self.relaunch(run_dir, k, install, from_base, to_base, from_stamp, purge)?;
            self.relaunches.push(r);
        }
        Ok(())
    }

    /// The lines for the attempt's report.
    pub fn report_lines(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "    session seed: {} ({}; install\\ {}); {}",
            if self.seed.info.ok() { "OK" } else { "FAILED" },
            self.seed.info.summary(),
            if self.seed.tree_ok() { "still at FROM" } else { "CHANGED BY THE SEED" },
            self.stamp_note()
        );
        if let Some(c) = self.seed.info.carried() {
            for w in &c.warnings {
                let _ = writeln!(s, "    session seed WARNING: {w}");
            }
        }
        let _ = writeln!(s, "    seed marker requests after the seed (stray, callback, chain / relaunch-check launches): {}", self.update_hits.len());
        if let Some((summary, _)) = &self.stray {
            let _ = writeln!(s, "    {summary}");
        }
        if let Some((verdict, _)) = &self.callback {
            let _ = writeln!(s, "    session: the updater's callback ran on ffprofile/ (--callback-profile same): {verdict}");
        }
        for p in self.points.iter().skip(1) {
            let _ = writeln!(s, "    session [{}]: load pick {}, seed {}; prefs flags {}", p.label, p.pick, p.on_disk, p.flags());
        }
        for r in &self.relaunches {
            let _ = writeln!(
                s,
                "    session relaunch {}: {} (hits {}, startup cache {}), load pick {}, seed {}; prefs flags {}",
                r.kind.label(),
                r.verdict.label(),
                r.hits(),
                r.cache(),
                r.point.pick,
                r.point.on_disk,
                r.point.flags()
            );
        }
        s
    }

    /// `session-status.txt`.
    pub fn render(&self) -> String {
        let mut s = String::from("SR-D1 seeded sweep attempt: session status\n");
        let _ = writeln!(s, "Note: {}.", self.stamp_note());
        match self.seed.info.carried() {
            None => {
                let _ = writeln!(s, "\n== Seed (session-seed.txt; its files in session-seed/) ==");
            }
            Some(c) => {
                let _ = writeln!(
                    s,
                    "\n== Seed carried from {} (SR-E1 --seed-from: seed-from.txt; the original session-seed.txt copied; \
the copied files in session-seed/) ==",
                    c.source.display()
                );
            }
        }
        s.push_str(&self.seed.info.render());
        s.push_str(&self.seed.render_tree());
        let _ = writeln!(
            s,
            "\n== Seed marker requests after the seed, before the session relaunches (the stray, the callback, \
a --chain TO launch, the --relaunch-check relaunch): {} ==",
            self.update_hits.len()
        );
        for (ms, path, owner) in &self.update_hits {
            let _ = writeln!(s, "  +{ms} ms: {path} ({owner})");
        }
        if let Some((_, full)) = &self.stray {
            let _ = writeln!(s, "\n== The pause stray's session (SR-D2, --stray-exit; its files in session-after-stray/) ==");
            s.push_str(full);
        }
        if let Some((_, full)) = &self.callback {
            let _ = writeln!(
                s,
                "\n== The updater's callback on ffprofile/ (SR-O3, --callback-profile same; before the \"after the updater\" point) =="
            );
            s.push_str(full);
        }
        let _ = writeln!(
            s,
            "\n== Profile points (SR6 prefs.js checks; flags: page vs the seeded value, size vs the previous point) =="
        );
        for p in &self.points {
            s.push_str(&p.render());
        }
        if !self.relaunches.is_empty() {
            let _ = writeln!(s, "\n== Session relaunches (--session-relaunch) ==");
            for r in &self.relaunches {
                s.push_str(&r.render());
            }
        }
        let _ = writeln!(s, "\n== Summary ==");
        let row = |s: &mut String, label: &str, v: &str, h: &str, c: &str, p: &SessionPoint| {
            let size = if p.prefs.exists { p.prefs.size.to_string() } else { "absent".to_string() };
            let _ =
                writeln!(s, "  {:<36} {:<14} {:<6} {:<10} {:<16} {:<40} {:<9} {}", label, v, h, c, p.pick, p.on_disk, size, p.flags());
        };
        let _ = writeln!(
            s,
            "  {:<36} {:<14} {:<6} {:<10} {:<16} {:<40} {:<9} flags",
            "point", "verdict", "hits", "cache", "load pick", "seed on disk", "prefs.js"
        );
        let seed_verdict = match (self.seed.info.carried().is_some(), self.seed.info.ok()) {
            (false, true) => "SEED-OK",
            (false, false) => "SEED-FAILED",
            (true, true) => "SEED-CARRIED",
            (true, false) => "CARRY-FAILED",
        };
        for (i, p) in self.points.iter().enumerate() {
            if i == 0 {
                row(&mut s, &p.label, seed_verdict, &self.seed.info.hits_label(), "-", p);
            } else if let (Some((v, h, c)), true) = (&self.callback_row, p.label.starts_with("after the updater")) {
                // SR-O12: the point right after the visible callback.
                row(&mut s, &format!("{} (visible callback)", p.label), v, h, c, p);
            } else {
                row(&mut s, &p.label, "-", "-", "-", p);
            }
        }
        for r in &self.relaunches {
            row(&mut s, &r.point.label, &r.verdict.label(), &r.hits(), r.cache(), &r.point);
        }
        s
    }
}

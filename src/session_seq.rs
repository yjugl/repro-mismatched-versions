//! SR-B3: a seeded session profile (`--seed-session`) and a race-free,
//! updater-free launch sequence on it (`--session-seq`), like `--swap-test`.
//!
//! Seed: a fresh session profile (`session_launch::new_session_profile`), its
//! `prefs.js` written before the first launch (`browser.startup.page` and
//! FROM's `browser.startup.homepage_override.mstone` / `.buildID`: see
//! `SEED_MSTONE_NOTE`), then FROM launched visible with N session-marker URLs
//! and ended `Clean` (or `KillAfterWrite`); optionally (SR2-run)
//! `browser.sessionstore.resume_session_once = true` written after its exit.
//! `session-seed.txt` records it.
//!
//! Sequence: each step copies its tree (`from`, `to` or a path) to the same
//! `<dir>/install` (an update in place), launches it on the seeded profile
//! with no URL (the seed must come back from the session files), and records
//! the marker hits, a verdict, the SR-B1 report and a copy of the profile's
//! session files in `<dir>/step<N>/`. Everything goes to `session-status.txt`.
//!
//! SR-C1: the `mix` tree (`--mix`, `mix.rs`), and two step mods that make a
//! healthy tree play a broken one (SR4): `+nopage` launches with
//! `browser.startup.page = 1` written into `prefs.js` and puts the value it
//! found back after the exit; `+strip` removes the seed from every session
//! file the launch wrote (`lastSessionState`, and the seeded recently closed
//! tabs / windows / group tabs, where a clean deferred exit keeps it), so the
//! files hold the homepage-only session a broken tree would write.
//!
//! SR-E1: `--seed-from <DIR>` (`SeedSource::From`, `carry_seed`) replaces the
//! seed launch by a copy of an earlier run's profile (without `parent.lock`);
//! the seed (URLs, marker port, FROM, the seeded prefs) comes from its run's
//! `session-seed.txt`, which is copied next to the new profile, and the carry
//! is recorded in `seed-from.txt`. Used by the sweep and `--session-seq`.
//!
//! SR-F1: `+click=<name>` (`SeqStep.click`, `uia::ClickSpec`) clicks a
//! button through UI Automation during the launch: the downgrade window's
//! (instead of `WM_CLOSE`; `Quit` = its `Exit`, `Create New Profile` refused
//! on the host) or `about:sessionrestore`'s (`Restore Session` / `Start New
//! Session`). A click that does not happen fails the run's exit code.
//!
//! SR-O9: `+purge` sets `MOZ_PURGE_CACHES=1` for that launch only
//! (`session_launch::set_purge_next`); every step reports its startup cache
//! (`session_launch::CachePurge`: purged by `+purge` or by the variable
//! inherited from the harness's environment, invalidated by Firefox itself,
//! or kept), and the summary has a `cache` column.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use serde_json::Value;

use crate::mar::read_ini_value;
use crate::profile::Stamp;
use crate::profile_root::{self, ProfileRootSpec, ProfileVolume, StepFill};
use crate::session::{self, seed_path, ExpectedSeed, PrefsFile, ProfileSessions};
use crate::session_launch::{self, SessionExit, SessionLaunch};
use crate::uia::ClickSpec;
use crate::updater::{self, mb};

/// Why the seed sets FROM's milestone prefs (SR-B2 finding): a launch with
/// URLs on the command line never calls `getFirstWindowArgs`, so it never
/// sets `browser.startup.homepage_override.mstone`; the next URL-less launch
/// would then take `needHomepageOverride`'s new-profile branch
/// (`BrowserContentHandler.sys.mjs:157-211` at 157.0b1). Seeding FROM's
/// values makes the profile one FROM has already been used on: a FROM launch
/// is `OVERRIDE_NONE`, a TO launch the real upgrade branch (`NEW_MSTONE`
/// across majors, `NEW_BUILD_ID` within one). The official branding's
/// `startup.homepage_override_url` is "" and no update is known to the
/// UpdateManager here, so neither opens a "What's new" tab.
pub const SEED_MSTONE_NOTE: &str = "browser.startup.homepage_override.mstone / .buildID = FROM's platform.ini \
Milestone / BuildID (a profile FROM already used: FROM launches take no homepage override, TO launches the \
upgrade branch; not the new-profile branch that a URL-less launch after a URL-only seed would take)";

const SEED_PREFS_HEAD: &str = "// SR-B3 seed prefs (bug1681745-repro), written before the first launch.";

/// `--seed-session` and its options.
#[derive(Clone, Debug)]
pub struct SeedSpec {
    /// Session-marker URLs to seed (one tab each).
    pub n: usize,
    /// `browser.startup.page` (`--startup-page`, default 3).
    pub startup_page: i64,
    /// `--resume-session-once`: `browser.sessionstore.resume_session_once = true`,
    /// written into `prefs.js` after the seed's exit (SR2-run: set before the
    /// launch, the seed's own `initSession` cleared it,
    /// `SessionStore.sys.mjs:810-816` at 157.0b1), as a "Restart to update"
    /// quit leaves it (`#onQuitApplication("restart")`, `:2448-2462`).
    pub resume_session_once: bool,
    /// `--seed-exit clean|kill`.
    pub exit: SessionExit,
}

/// SR-E1: where a profile's seed comes from.
#[derive(Clone, Debug)]
pub enum SeedSource {
    /// `--seed-session`: a FROM launch on a fresh profile.
    Fresh(SeedSpec),
    /// `--seed-from <DIR>`: an earlier run's profile, copied.
    From(PathBuf),
}

/// How the seed got there.
pub enum SeedOrigin {
    /// `--seed-session`: the seed launch (SR-B3).
    Launch(SessionLaunch),
    /// `--seed-from` (SR-E1): the earlier profile copied, no launch.
    Carried(CarriedSeed),
}

/// SR-E1 `--seed-from <DIR>`: the earlier profile and its run's seed record.
pub struct CarriedSeed {
    /// DIR, as given.
    pub source: PathBuf,
    /// Its run's `session-seed.txt` (DIR's parent's, else DIR's own).
    pub seed_txt: PathBuf,
    /// That file's text (copied next to the new profile as `session-seed.txt`).
    pub seed_text: String,
    /// This harness process's marker port (the seed's is `SeedInfo::port`).
    pub port_now: u16,
    /// The copied profile's stamp, and this run's FROM stamp.
    pub stamp: Option<Stamp>,
    pub run_from: Stamp,
    /// Warnings (marker ports differ, ...): recorded, not failures.
    pub warnings: Vec<String>,
}

/// What the seed did (`session-seed.txt`; `seed-from.txt` for a carried seed).
pub struct SeedInfo {
    pub profile: PathBuf,
    pub urls: Vec<String>,
    /// The marker port the seed's URLs point at.
    pub port: u16,
    /// The seed's FROM (for a carried seed: the original seed's).
    pub from_label: String,
    pub from_stamp: Stamp,
    pub milestone: String,
    /// The seed's `prefs.js` before its first launch (for a carried seed: the
    /// `user_pref` lines the original `session-seed.txt` lists).
    pub prefs_js: String,
    /// `user_pref` lines written into `prefs.js` after the seed's exit
    /// (`--resume-session-once`, SR2-run).
    pub prefs_after: Vec<String>,
    pub origin: SeedOrigin,
    pub checks: Vec<(String, bool)>,
    pub report: String,
}

impl SeedInfo {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|(_, ok)| *ok)
    }

    pub fn expected(&self) -> ExpectedSeed {
        ExpectedSeed { paths: self.urls.iter().filter_map(|u| seed_path(u)).collect(), source: "the seed".to_string() }
    }

    /// The seed launch (none for a carried seed).
    pub fn launch(&self) -> Option<&SessionLaunch> {
        match &self.origin {
            SeedOrigin::Launch(l) => Some(l),
            SeedOrigin::Carried(_) => None,
        }
    }

    pub fn carried(&self) -> Option<&CarriedSeed> {
        match &self.origin {
            SeedOrigin::Carried(c) => Some(c),
            SeedOrigin::Launch(_) => None,
        }
    }

    /// The seed launch's hits (`h/o`), or `carried`.
    pub fn hits_label(&self) -> String {
        match self.launch() {
            Some(l) => {
                let (h, o) = l.hit_count();
                format!("{h}/{o}")
            }
            None => "carried".to_string(),
        }
    }

    /// `<h>/<o> hits, <end>` for a seed launch, `carried from <DIR> (--seed-from)`.
    pub fn summary(&self) -> String {
        match self.launch() {
            Some(_) => format!("{} hits, {}", self.hits_label(), self.end_label()),
            None => self.end_label(),
        }
    }

    /// How the seed launch ended, or where a carried seed comes from.
    pub fn end_label(&self) -> String {
        match &self.origin {
            SeedOrigin::Launch(l) => l.end_label(),
            SeedOrigin::Carried(c) => format!("carried from {} (--seed-from)", c.source.display()),
        }
    }

    /// The marker path prefix of the seed's URLs,
    /// `/bug1681745-repro/session/<the seed's run>/`.
    pub fn path_prefix(&self) -> String {
        self.urls
            .first()
            .and_then(|u| seed_path(u))
            .and_then(|p| p.rsplit_once('/').map(|(d, _)| format!("{d}/")))
            .unwrap_or_else(|| session::SEED_PATH_PREFIX.to_string())
    }

    /// `session-seed.txt` (SR-B1's `read_seed_file` takes every seeded URL in
    /// it); for a carried seed, the `seed-from.txt` record.
    pub fn render(&self) -> String {
        let launch = match &self.origin {
            SeedOrigin::Launch(l) => l,
            SeedOrigin::Carried(c) => return self.render_carried(c),
        };
        let mut s = String::new();
        let _ = writeln!(s, "SR-B3 session seed: {}", if self.ok() { "OK" } else { "FAILED" });
        let _ = writeln!(s, "profile: {}", self.profile.display());
        let _ = writeln!(
            s,
            "FROM: {} (version {}, app build ID {}, platform build ID {}, Milestone {})",
            self.from_label,
            self.from_stamp.version,
            self.from_stamp.app_build_id,
            self.from_stamp.platform_build_id,
            self.milestone
        );
        let _ = writeln!(s, "marker port: {}", self.port);
        let _ = writeln!(s, "exit mode: {}", launch.exit_mode.label());
        let _ = writeln!(s, "prefs.js written before the first launch:");
        for l in self.prefs_js.lines().filter(|l| l.starts_with("user_pref")) {
            let _ = writeln!(s, "  {l}");
        }
        let _ = writeln!(s, "  ({SEED_MSTONE_NOTE})");
        if !self.prefs_after.is_empty() {
            let _ = writeln!(
                s,
                "prefs.js lines written after the seed's exit (as a \"Restart to update\" quit leaves them; \
set before the launch, the seed's own initSession would clear it):"
            );
            for l in &self.prefs_after {
                let _ = writeln!(s, "  {l}");
            }
        }
        let _ = writeln!(s, "URLs ({}):", self.urls.len());
        for u in &self.urls {
            let _ = writeln!(s, "  {u}");
        }
        s.push_str(&launch.render());
        let _ = writeln!(s, "  seed checks:");
        for (what, ok) in &self.checks {
            let _ = writeln!(s, "    [{}] {what}", if *ok { "ok" } else { "FAIL" });
        }
        let _ = writeln!(s, "session report right after the seed:");
        for l in self.report.lines() {
            let _ = writeln!(s, "  {l}");
        }
        s
    }

    /// `seed-from.txt` (SR-E1): the copy, the checks and warnings, the copied
    /// profile's report, then the original seed record.
    fn render_carried(&self, c: &CarriedSeed) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "SR-E1 carried seed (--seed-from): {}", if self.ok() { "OK" } else { "FAILED" });
        let _ = writeln!(s, "source profile: {} (copied without parent.lock)", c.source.display());
        let _ = writeln!(s, "profile: {}", self.profile.display());
        let _ = writeln!(s, "seed record: {} (copied next to the profile as session-seed.txt)", c.seed_txt.display());
        let _ = writeln!(
            s,
            "original seed's FROM: {} (version {}, platform build ID {}); this run's FROM stamp: {}",
            self.from_label, self.from_stamp.version, self.from_stamp.platform_build_id, c.run_from
        );
        let _ = writeln!(
            s,
            "marker port: the seed's URLs {}, this run's listener {}{}",
            self.port,
            c.port_now,
            if self.port == c.port_now { " (same: restored tabs reach the marker)" } else { " (DIFFERENT, see the warnings)" }
        );
        let _ = writeln!(
            s,
            "carried profile stamp: {} ({})",
            c.stamp.as_ref().map_or("(none)".to_string(), |s| s.to_string()),
            stamp_relation(c.stamp.as_ref(), &c.run_from)
        );
        let _ = writeln!(
            s,
            "seeded browser.startup.page (the SR6 reference): {}",
            seeded_page(&self.prefs_js).map_or("(unset)".to_string(), |p| p.to_string())
        );
        let _ = writeln!(s, "URLs ({}):", self.urls.len());
        for u in &self.urls {
            let _ = writeln!(s, "  {u}");
        }
        let _ = writeln!(s, "  seed checks:");
        for (what, ok) in &self.checks {
            let _ = writeln!(s, "    [{}] {what}", if *ok { "ok" } else { "FAIL" });
        }
        for w in &c.warnings {
            let _ = writeln!(s, "  WARNING: {w}");
        }
        let _ = writeln!(s, "session report of the copied profile:");
        for l in self.report.lines() {
            let _ = writeln!(s, "  {l}");
        }
        let _ = writeln!(s, "the original seed record ({}):", c.seed_txt.display());
        for l in c.seed_text.lines() {
            let _ = writeln!(s, "  | {l}");
        }
        s
    }
}

/// `browser.startup.page` in a seed's `prefs.js` text.
pub fn seeded_page(prefs_js: &str) -> Option<i64> {
    prefs_js.lines().filter_map(session::parse_user_pref).find(|(n, _)| n == PAGE_PREF).and_then(|(_, v)| v.trim().parse().ok())
}

/// A carried profile's stamp against this run's FROM.
fn stamp_relation(stamp: Option<&Stamp>, from: &Stamp) -> String {
    let Some(st) = stamp else { return "no stamp".to_string() };
    let (a, b) = (crate::profile::major(&st.version), crate::profile::major(&from.version));
    if st == from {
        "this run's FROM build".to_string()
    } else if a > b {
        format!("AHEAD of this run's FROM (major {a} > {b}): FROM shows the downgrade window on it")
    } else if a < b {
        format!("older than this run's FROM (major {a} < {b})")
    } else {
        "same major as this run's FROM, another build".to_string()
    }
}

/// What `carry_seed` takes from a `session-seed.txt` (`SeedInfo::render`'s
/// format; a carried seed's run holds a copy of the original).
struct SeedRecord {
    urls: Vec<String>,
    port: u16,
    from_label: String,
    from_stamp: Stamp,
    milestone: String,
    prefs_js: String,
}

fn parse_seed_record(text: &str) -> Result<SeedRecord, String> {
    let mut port = None;
    let mut from = None;
    let mut urls = Vec::new();
    let mut prefs = String::new();
    let mut block = "";
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("marker port: ") {
            port = port.or_else(|| v.trim().parse::<u16>().ok());
        } else if let Some(v) = line.strip_prefix("FROM: ") {
            from = from.or(Some(v.to_string()));
        }
        if line.starts_with("prefs.js written before the first launch:") {
            block = "prefs";
            continue;
        }
        if line.starts_with("URLs (") {
            block = "urls";
            continue;
        }
        if !line.starts_with("  ") {
            block = "";
            continue;
        }
        let t = line.trim();
        match block {
            "prefs" if t.starts_with("user_pref(") => {
                prefs.push_str(t);
                prefs.push_str("\r\n");
            }
            "urls" if seed_path(t).is_some() => urls.push(t.to_string()),
            "urls" => block = "",
            _ => {}
        }
    }
    let port = port.ok_or("no `marker port:` line")?;
    let from = from.ok_or("no `FROM:` line")?;
    if urls.is_empty() {
        return Err("no seeded URL under `URLs (N):`".to_string());
    }
    // `<label> (version V, app build ID A, platform build ID P, Milestone M)`
    let (label, rest) = from.split_once(" (").ok_or_else(|| format!("FROM line {from:?}"))?;
    let field = |key: &str| -> Result<String, String> {
        rest.trim_end_matches(')')
            .split(", ")
            .find_map(|f| f.strip_prefix(key).map(|v| v.trim().to_string()))
            .ok_or_else(|| format!("FROM line {from:?}: no {key}"))
    };
    Ok(SeedRecord {
        urls,
        port,
        from_label: label.to_string(),
        from_stamp: Stamp {
            version: field("version ")?,
            app_build_id: field("app build ID ")?,
            platform_build_id: field("platform build ID ")?,
        },
        milestone: field("Milestone ")?,
        prefs_js: prefs,
    })
}

/// The `session-seed.txt` of a `--seed-from` profile's run: DIR's parent's
/// (`<snapshot>/ffprofile-session-tree/`, `<session-n>/ffprofile/`), else
/// DIR's own.
pub fn seed_record_path(src: &Path) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(p) = src.parent() {
        candidates.push(p.join("session-seed.txt"));
    }
    candidates.push(src.join("session-seed.txt"));
    candidates.iter().find(|c| c.is_file()).cloned().ok_or_else(|| {
        format!(
            "--seed-from {}: no session-seed.txt in its parent nor in it (give the profile of a seeded run, \
e.g. <snapshot>/ffprofile-session-tree or work/session-<n>/ffprofile)",
            src.display()
        )
    })
}

/// The seed's marker port of a `--seed-from` profile's run (adopted when no
/// `--marker-port` is given).
pub fn seed_record_port(src: &Path) -> Result<u16, String> {
    let path = seed_record_path(src)?;
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_seed_record(&text).map(|r| r.port).map_err(|e| format!("{}: {e}", path.display()))
}

/// SR-E1: point the copied profile's `pkcs11.txt` at the profile itself.
/// NSS records its database directory there as an absolute path
/// (`configdir='sql:<dir>'`); a copy keeps the original's (for a snapshot's
/// `ffprofile-session-*`, the run's `ffprofile` before the rename), so the
/// carried profile would use another directory's (or no) `cert9.db` /
/// `key4.db`. Returns what was done, for the seed checks.
fn repoint_pkcs11(profile: &Path) -> Result<String, String> {
    let path = profile.join("pkcs11.txt");
    let Ok(text) = fs::read_to_string(&path) else { return Ok("pkcs11.txt: none in the copy".to_string()) };
    let key = "configdir='sql:";
    let Some(start) = text.find(key).map(|i| i + key.len()) else {
        return Ok("pkcs11.txt: no configdir, left as it is".to_string());
    };
    let Some(len) = text[start..].find('\'') else { return Ok("pkcs11.txt: unterminated configdir, left as it is".to_string()) };
    let old = &text[start..start + len];
    // NSS writes the path with doubled backslashes.
    let new = profile.to_string_lossy().replace('\\', "\\\\");
    if old == new {
        return Ok("pkcs11.txt: configdir already the copy's".to_string());
    }
    let out = format!("{}{new}{}", &text[..start], &text[start + len..]);
    fs::write(&path, out).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(format!("pkcs11.txt: NSS configdir {} -> the copy (NSS keeps an absolute path)", old.replace("\\\\", "\\")))
}

/// SR-E1 `--seed-from <DIR>`: `profile` replaced by a copy of `src` (without
/// `parent.lock`), the seed taken from `src`'s run's `session-seed.txt`, no
/// launch. `install` is this run's FROM (for the stamp comparison). The
/// caller writes the original record next to the profile (`session-seed.txt`)
/// and this one's `render()` as `seed-from.txt`.
pub fn carry_seed(src: &Path, profile: &Path, install: &Path) -> Result<SeedInfo, String> {
    if !src.is_dir() {
        return Err(format!("--seed-from {}: not a directory", src.display()));
    }
    if !src.join("prefs.js").is_file() {
        return Err(format!("--seed-from {}: no prefs.js (not a profile)", src.display()));
    }
    let seed_txt = seed_record_path(src)?;
    let seed_text = fs::read_to_string(&seed_txt).map_err(|e| format!("read {}: {e}", seed_txt.display()))?;
    let rec = parse_seed_record(&seed_text).map_err(|e| format!("{}: {e}", seed_txt.display()))?;
    let run_from = Stamp::expected(install)?;
    updater::remove_tree_retry(profile)?;
    updater::copy_profile(src, profile)?;
    // The session test prefs (already there in a seeded run's profile).
    session_launch::ensure_session_user_js(profile)?;
    let pkcs11 = repoint_pkcs11(profile)?;
    let port_now = updater::marker_port()?;
    let mut warnings = Vec::new();
    if port_now != rec.port {
        warnings.push(format!(
            "the seed's URLs point at marker port {} but this run's listener is on {port_now}: restored tabs \
do not reach it, so launch verdicts read NOT-RESTORED; the on-disk counts (seed verdicts) still work. \
Re-run with --marker-port {}.",
            rec.port, rec.port
        ));
    }
    let stamp = Stamp::read(profile);
    if stamp.as_ref().is_some_and(|s| crate::profile::major(&s.version) > crate::profile::major(&run_from.version)) {
        warnings.push(format!("the carried profile is {}.", stamp_relation(stamp.as_ref(), &run_from)));
    }
    let expected = ExpectedSeed { paths: rec.urls.iter().filter_map(|u| seed_path(u)).collect(), source: "the seed".to_string() };
    let ps = ProfileSessions::read(profile);
    let checks = vec![
        (format!("{}: {} seeded URL(s), marker port {}", seed_txt.display(), rec.urls.len(), rec.port), true),
        (format!("profile copied from {}", src.display()), true),
        (pkcs11, true),
        (format!("the copied profile's seed on disk: {} (recorded, not a condition)", ps.verdict(&expected)), true),
    ];
    Ok(SeedInfo {
        profile: profile.to_path_buf(),
        urls: rec.urls,
        port: rec.port,
        from_label: rec.from_label,
        from_stamp: rec.from_stamp,
        milestone: rec.milestone,
        prefs_js: rec.prefs_js,
        prefs_after: Vec::new(),
        origin: SeedOrigin::Carried(CarriedSeed { source: src.to_path_buf(), seed_txt, seed_text, port_now, stamp, run_from, warnings }),
        checks,
        report: ps.report(&expected),
    })
}

/// The seed's `prefs.js` (before the first launch).
fn seed_prefs_js(spec: &SeedSpec, milestone: &str, build_id: &str) -> String {
    let mut js = format!("{SEED_PREFS_HEAD}\r\n");
    let _ = write!(js, "user_pref(\"browser.startup.page\", {});\r\n", spec.startup_page);
    let _ = write!(js, "user_pref(\"browser.startup.homepage_override.mstone\", \"{milestone}\");\r\n");
    let _ = write!(js, "user_pref(\"browser.startup.homepage_override.buildID\", \"{build_id}\");\r\n");
    js
}

/// The seeded paths of a profile file's open tabs (empty if absent or unreadable).
fn file_seeded(ps: &ProfileSessions, key: &str) -> BTreeSet<String> {
    ps.files
        .iter()
        .find(|f| f.key == key)
        .and_then(|f| f.summary.as_ref().ok())
        .map(|s| s.state.seeded())
        .unwrap_or_default()
}

/// Seed `profile` (created fresh) with `install` (FROM): prefs.js, then a
/// visible launch with `spec.n` marker URLs for `run`, ended as `spec.exit`.
/// Reusable by the sweep (SR-D1).
pub fn seed_profile(install: &Path, profile: &Path, run: &str, spec: &SeedSpec, from_label: &str) -> Result<SeedInfo, String> {
    if spec.exit != SessionExit::Clean && spec.exit != SessionExit::KillAfterWrite {
        return Err("--seed-exit: clean or kill".to_string());
    }
    let from_stamp = Stamp::expected(install)?;
    let pini = install.join("platform.ini");
    let milestone =
        read_ini_value(&pini, "Build", "Milestone").ok_or_else(|| format!("{}: missing [Build] Milestone", pini.display()))?;
    session_launch::new_session_profile(profile)?;
    let prefs_js = seed_prefs_js(spec, &milestone, &from_stamp.platform_build_id);
    let prefs_path = profile.join("prefs.js");
    fs::write(&prefs_path, &prefs_js).map_err(|e| format!("write {}: {e}", prefs_path.display()))?;
    let urls = session_launch::session_urls(run, spec.n)?;
    let port = updater::marker_port()?;
    let label = format!("seed-{}", spec.exit.label());
    let launch = session_launch::session_launch(install, profile, &urls, &urls, spec.exit, true, &label, &[], None)?;

    let expected: BTreeSet<String> = urls.iter().filter_map(|u| seed_path(u)).collect();
    let ps = ProfileSessions::read(profile);
    let (hit, of) = launch.hit_count();
    let mut checks = vec![(format!("{hit} marker hit(s) of {of}"), hit == of)];
    let crashed = ps.checkpoints.as_ref().map(|c| c.crashed());
    match spec.exit {
        SessionExit::Clean => {
            // SR-C1: killed after a complete final write counts (CLEAN-THEN-KILLED).
            checks.push((
                format!("clean exit (exit 0, or killed after a complete final write): {}", launch.end_label()),
                launch.clean_exit_ok(),
            ));
            checks.push((
                "sessionstore.jsonlz4 written, holding every URL".to_string(),
                launch.clean_written && expected.is_subset(&file_seeded(&ps, "clean")),
            ));
            checks.push(("sessionCheckpoints.json: clean exit".to_string(), crashed == Some(false)));
        }
        _ => {
            checks.push((
                "recovery.jsonlz4 written, holding every URL".to_string(),
                launch.recovery_ms.is_some() && expected.is_subset(&file_seeded(&ps, "recovery")),
            ));
            checks.push(("sessionCheckpoints.json: crash".to_string(), crashed == Some(true)));
        }
    }
    // SR2-run: resume_session_once after the exit, as a restart quit leaves it.
    let mut prefs_after = Vec::new();
    let ps = if spec.resume_session_once {
        set_pref_line(&prefs_path, ONCE_PREF, Some("true"))?;
        prefs_after.push(format!("user_pref(\"{ONCE_PREF}\", true);"));
        let ps = ProfileSessions::read(profile);
        let once = ps.prefs.raw(ONCE_PREF).map(str::trim).map(str::to_string);
        checks.push((
            format!("prefs.js {ONCE_PREF} = true after the seed (found {})", once.as_deref().unwrap_or("(unset)")),
            once.as_deref() == Some("true"),
        ));
        ps
    } else {
        ps
    };
    let page = ps.prefs.raw("browser.startup.page").map(str::trim).map(str::to_string);
    // A value equal to the default (1) is not written back by Firefox (SR-B2).
    let page_ok = page.as_deref() == Some(spec.startup_page.to_string().as_str()) || (spec.startup_page == 1 && page.is_none());
    checks.push((
        format!("prefs.js browser.startup.page = {} after the seed (found {})", spec.startup_page, page.as_deref().unwrap_or("(unset)")),
        page_ok,
    ));
    // SR-O8: a stalled seed (SR3-run's ESR 140 seed) is named as such.
    checks.push((
        "delayed startup finished (SR-O8: initSession before the harness ended it, not STALLED)".to_string(),
        !launch.stalled(),
    ));
    // SR-O7: a seed that met the Troubleshoot Mode prompt (Shift held) is named as such.
    checks.push((
        format!(
            "no Troubleshoot Mode prompt (SR-O7){}",
            launch.troubleshoot_prompt.as_ref().map_or(String::new(), |t| format!(": {}", t.window))
        ),
        launch.troubleshoot_prompt.is_none(),
    ));
    checks.push(("no process left from the tree".to_string(), launch.leftover.is_empty()));
    let info = SeedInfo {
        profile: profile.to_path_buf(),
        urls,
        port,
        from_label: from_label.to_string(),
        from_stamp,
        milestone,
        prefs_js,
        prefs_after,
        origin: SeedOrigin::Launch(launch),
        checks,
        report: String::new(),
    };
    let report = ps.report(&info.expected());
    Ok(SeedInfo { report, ..info })
}

/// Seed `profile` (`--seed-session`, a FROM launch of `install`) or carry an
/// earlier run's profile into it (`--seed-from`, SR-E1).
pub fn seed_from_source(source: &SeedSource, install: &Path, profile: &Path, run: &str, from_label: &str) -> Result<SeedInfo, String> {
    match source {
        SeedSource::Fresh(spec) => seed_profile(install, profile, run, spec, from_label),
        SeedSource::From(src) => carry_seed(src, profile, install),
    }
}

/// The seed's records in `dir`: `session-seed.txt` (the seed's own record,
/// or for a carried seed a copy of the original, whose URLs SR-B1 and the
/// pause stray read) and, carried, `seed-from.txt`. Returns the path of
/// `session-seed.txt`.
pub fn write_seed_records(info: &SeedInfo, dir: &Path) -> Result<PathBuf, String> {
    let seed_txt = dir.join("session-seed.txt");
    let write = |p: &Path, text: &str| fs::write(p, text).map_err(|e| format!("write {}: {e}", p.display()));
    match info.carried() {
        None => write(&seed_txt, &info.render())?,
        Some(c) => {
            write(&seed_txt, &c.seed_text)?;
            write(&dir.join("seed-from.txt"), &info.render())?;
        }
    }
    Ok(seed_txt)
}

// ---------------------------------------------------------------------------
// --session-seq

/// A step's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepTree {
    From,
    To,
    /// SR-C1: the `--mix` tree.
    Mix,
    /// An install directory (e.g. a snapshot's `install/`).
    Path(PathBuf),
}

/// A step modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepMod {
    Headless,
    AllowDowngrade,
    /// SR-C1: `browser.startup.page = 1` in `prefs.js` for the launch, the
    /// value found put back after it.
    NoPage,
    /// SR-C1: the seed removed from the session files the launch wrote.
    Strip,
    /// SR-O9: `MOZ_PURGE_CACHES=1` for this launch only (the startup cache
    /// rebuilt from the tree, as after a version change).
    Purge,
    /// SR-O16: `-safe-mode` on the command line (= Shift held at the start):
    /// requested Troubleshoot Mode, its prompt closed = quit unless `+click=Open`.
    Safe,
}

impl StepMod {
    fn label(self) -> &'static str {
        match self {
            StepMod::Headless => "headless",
            StepMod::AllowDowngrade => "allow-downgrade",
            StepMod::NoPage => "nopage",
            StepMod::Strip => "strip",
            StepMod::Purge => "purge",
            StepMod::Safe => "safe",
        }
    }
}

/// `<tree>:<exit>[+<mod>...]`.
#[derive(Clone, Debug)]
pub struct SeqStep {
    pub text: String,
    pub tree: StepTree,
    pub exit: SessionExit,
    pub mods: Vec<StepMod>,
    /// SR-F1 `+click=<name>`: a button clicked through UI Automation (the
    /// downgrade window's, or `about:sessionrestore`'s).
    pub click: Option<ClickSpec>,
    /// SR6b-run `+free=<BYTES>` / `+hold=<BYTES>` / `+unfill` (`--profile-root`).
    pub fill: Option<StepFill>,
    /// SR-O14 `+pref=<NAME>=<VALUE>` (repeatable): `user_pref(NAME, VALUE)`
    /// written into `prefs.js` before the launch and kept (a user setting
    /// changed for good, unlike `+nopage`); VALUE is the raw literal.
    pub prefs: Vec<(String, String)>,
}

impl SeqStep {
    pub fn parse(s: &str) -> Result<SeqStep, String> {
        // The last ':' separates the tree from the exit (a path may hold `D:`).
        let (tree, rest) = s.rsplit_once(':').ok_or_else(|| format!("step '{s}': expected <tree>:<exit>[+<mod>...]"))?;
        let tree = match tree {
            "from" => StepTree::From,
            "to" => StepTree::To,
            "mix" => StepTree::Mix,
            "" => return Err(format!("step '{s}': empty tree")),
            p => StepTree::Path(PathBuf::from(p)),
        };
        let mut parts = rest.split('+');
        let exit = SessionExit::parse(parts.next().unwrap_or("")).map_err(|e| format!("step '{s}': {e}"))?;
        let mut mods = Vec::new();
        let mut click: Option<ClickSpec> = None;
        let mut fill: Option<StepFill> = None;
        let mut prefs: Vec<(String, String)> = Vec::new();
        for m in parts {
            let bytes = |v: &str| {
                crate::parse_signed_bytes(v)
                    .filter(|n| *n >= 0)
                    .map(|n| n as u64)
                    .ok_or_else(|| format!("step '{s}': bad byte count in '+{m}' (K/M/G suffix)"))
            };
            let f = if let Some(v) = m.strip_prefix("free=") {
                Some(StepFill::Free(bytes(v)?))
            } else if let Some(v) = m.strip_prefix("hold=") {
                Some(StepFill::Hold(bytes(v)?))
            } else if m == "unfill" {
                Some(StepFill::Unfill)
            } else {
                None
            };
            if let Some(f) = f {
                if fill.is_some() {
                    return Err(format!("step '{s}': one of +free= / +hold= / +unfill per step"));
                }
                fill = Some(f);
                continue;
            }
            if let Some(kv) = m.strip_prefix("pref=") {
                prefs.push(parse_step_pref(kv).map_err(|e| format!("step '{s}': +pref: {e}"))?);
                continue;
            }
            if let Some(name) = m.strip_prefix("click=") {
                let c = ClickSpec::parse(name).map_err(|e| format!("step '{s}': +click: {e}"))?;
                // SR-O16: a second click only as `+click=Open` + an about:sessionrestore button.
                click = Some(match click.take() {
                    None => c,
                    Some(first) => ClickSpec::with_then(first, c).map_err(|e| format!("step '{s}': +click: {e}"))?,
                });
                continue;
            }
            let m = match m {
                "headless" => StepMod::Headless,
                "allow-downgrade" => StepMod::AllowDowngrade,
                "nopage" => StepMod::NoPage,
                "strip" => StepMod::Strip,
                "purge" => StepMod::Purge,
                "safe" => StepMod::Safe,
                _ => {
                    return Err(format!(
                        "step '{s}': unknown mod '+{m}' (headless, allow-downgrade, nopage, strip, purge, safe, \
click=<name>, free=<BYTES>, hold=<BYTES>, unfill, pref=<NAME>=<VALUE>)"
                    ))
                }
            };
            if !mods.contains(&m) {
                mods.push(m);
            }
        }
        if mods.contains(&StepMod::Headless) && exit.is_clean() {
            return Err(format!("step '{s}': +headless needs a kill or wait<secs> exit (a clean or close<secs> exit needs a window)"));
        }
        if mods.contains(&StepMod::Headless) && click.is_some() {
            return Err(format!("step '{s}': +click needs a visible launch (not +headless)"));
        }
        if mods.contains(&StepMod::NoPage) && prefs.iter().any(|(n, _)| n == PAGE_PREF) {
            return Err(format!("step '{s}': +nopage and +pref={PAGE_PREF}=... in one step"));
        }
        Ok(SeqStep { text: s.to_string(), tree, exit, mods, click, fill, prefs })
    }

    pub fn parse_list(v: &str) -> Result<Vec<SeqStep>, String> {
        let steps: Vec<SeqStep> = v.split(',').filter(|s| !s.is_empty()).map(SeqStep::parse).collect::<Result<_, _>>()?;
        if steps.is_empty() {
            return Err("--session-seq requires at least one step".to_string());
        }
        Ok(steps)
    }

    fn has(&self, m: StepMod) -> bool {
        self.mods.contains(&m)
    }

    fn label(&self) -> String {
        let tree = match &self.tree {
            StepTree::From => "from".to_string(),
            StepTree::To => "to".to_string(),
            StepTree::Mix => "mix".to_string(),
            StepTree::Path(_) => "path".to_string(),
        };
        let mut l = format!("{tree}-{}", self.exit.label());
        for m in &self.mods {
            l.push('-');
            l.push_str(m.label());
        }
        if let Some(c) = &self.click {
            l.push('-');
            l.push_str(&c.label());
        }
        if let Some(f) = &self.fill {
            l.push('-');
            l.push_str(&f.label());
        }
        if !self.prefs.is_empty() {
            l.push_str("-pref");
        }
        l
    }
}

/// SR-O14: `<NAME>=<VALUE>` of a `+pref=` step mod; VALUE = `true`, `false`,
/// an integer or a double-quoted string (no `+` / `,` / `:`, the step
/// separators).
fn parse_step_pref(kv: &str) -> Result<(String, String), String> {
    let (name, value) = kv.split_once('=').ok_or_else(|| format!("'{kv}': expected <NAME>=<VALUE>"))?;
    if name.is_empty() || name.contains(['"', '\\', ' ']) {
        return Err(format!("'{kv}': bad pref name"));
    }
    let ok = value == "true"
        || value == "false"
        || value.parse::<i64>().is_ok()
        || (value.len() >= 2 && value.starts_with('"') && value.ends_with('"') && !value[1..value.len() - 1].contains(['"', '\\']));
    if !ok {
        return Err(format!("'{kv}': VALUE must be true, false, an integer or a \"string\""));
    }
    Ok((name.to_string(), value.to_string()))
}

/// SR6b-run: `size B, mtime <ms since the epoch>` of a file (`None` if absent).
fn file_stamp(path: &Path) -> Option<String> {
    let m = fs::metadata(path).ok()?;
    let t = m.modified().ok().and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis());
    Some(format!("{} B, mtime {t}", m.len()))
}

/// SR6b-run: temp files a failed write may leave (`*.tmp` in the profile and
/// `sessionstore-backups`, `prefs*.js` other than `prefs.js`), with sizes.
fn leftover_tmp(profile: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for (dir, rel) in [(profile.to_path_buf(), ""), (profile.join("sessionstore-backups"), "sessionstore-backups/")] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let prefs_tmp = rel.is_empty() && lower.starts_with("prefs") && lower.ends_with(".js") && lower != "prefs.js";
            if lower.ends_with(".tmp") || prefs_tmp {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(format!("{rel}{name} ({len} B)"));
            }
        }
    }
    out.sort();
    out
}

/// SR6b-run `--seed-pad [top:]<BYTES>`: where the padding goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedPad {
    /// In `global` (`GlobalState`, carried into every later write by any
    /// build that loads the file: the session itself becomes large).
    Global(u64),
    /// At the top level (dropped by the next write: only the file the next
    /// launch copies to its upgrade backup is large).
    Top(u64),
}

/// The key of the padding (`global.<key>` or `<key>`).
pub const SEED_PAD_KEY: &str = "bug1681745-repro-pad";

impl SeedPad {
    pub fn parse(v: &str) -> Result<SeedPad, String> {
        let (top, body) = match v.strip_prefix("top:") {
            Some(b) => (true, b),
            None => (false, v.strip_prefix("global:").unwrap_or(v)),
        };
        let n = crate::parse_signed_bytes(body)
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("bad --seed-pad: {v} ([global:|top:]BYTES, K/M suffix)"))? as u64;
        Ok(if top { SeedPad::Top(n) } else { SeedPad::Global(n) })
    }

    pub fn label(&self) -> String {
        match self {
            SeedPad::Global(n) => format!("global:{n}"),
            SeedPad::Top(n) => format!("top:{n}"),
        }
    }
}

static SEED_PAD: std::sync::OnceLock<SeedPad> = std::sync::OnceLock::new();

pub fn set_seed_pad(p: SeedPad) {
    let _ = SEED_PAD.set(p);
}

/// `n` pseudo-random base64-alphabet characters (xorshift, time-seeded):
/// incompressible for LZ4, so the file grows by about `n` bytes.
fn pad_string(n: u64) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut x: u64 = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0x9E37_79B9, |d| d.as_nanos() as u64) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ALPHA[(x >> 58) as usize] as char
        })
        .collect()
}

/// SR6b-run: pad the seed's session files (`sessionstore.jsonlz4`,
/// `recovery.jsonlz4`, `recovery.baklz4`, whichever exist) in place;
/// each re-read to check. Returns one line per file.
fn pad_seed_files(profile: &Path, pad: SeedPad) -> Result<Vec<String>, String> {
    let n = match pad {
        SeedPad::Global(n) | SeedPad::Top(n) => n,
    };
    let mut lines = Vec::new();
    for rel in ["sessionstore.jsonlz4", "sessionstore-backups/recovery.jsonlz4", "sessionstore-backups/recovery.baklz4"] {
        let path = profile.join(rel);
        let Ok(data) = fs::read(&path) else { continue };
        let json = session::mozlz4_decode(&data).map_err(|e| format!("--seed-pad: {}: {e}", path.display()))?;
        let mut v: Value = serde_json::from_slice(&json).map_err(|e| format!("--seed-pad: {}: {e}", path.display()))?;
        let obj = v.as_object_mut().ok_or_else(|| format!("--seed-pad: {}: not an object", path.display()))?;
        match pad {
            SeedPad::Top(_) => {
                obj.insert(SEED_PAD_KEY.to_string(), Value::String(pad_string(n)));
            }
            SeedPad::Global(_) => {
                let g = obj.entry("global").or_insert_with(|| Value::Object(Default::default()));
                let g = g.as_object_mut().ok_or_else(|| format!("--seed-pad: {}: `global` is not an object", path.display()))?;
                g.insert(SEED_PAD_KEY.to_string(), Value::String(pad_string(n)));
            }
        }
        let text = serde_json::to_vec(&v).map_err(|e| format!("--seed-pad: {}: {e}", path.display()))?;
        let enc = session::mozlz4_encode(&text).map_err(|e| format!("--seed-pad: {}: {e}", path.display()))?;
        fs::write(&path, &enc).map_err(|e| format!("--seed-pad: write {}: {e}", path.display()))?;
        // Re-read: it decodes and still holds the seed's tabs.
        let back = fs::read(&path).map_err(|e| format!("--seed-pad: re-read {}: {e}", path.display()))?;
        let ok = session::mozlz4_decode(&back)
            .ok()
            .and_then(|j| serde_json::from_slice::<Value>(&j).ok())
            .map(|v| session::summarize(&v).state.seeded().len())
            .unwrap_or(0);
        lines.push(format!("{rel}: {} -> {} B ({} seeded URL(s) after)", data.len(), back.len(), ok));
    }
    Ok(lines)
}

/// The relaunch verdict of a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepVerdict {
    /// Every seeded URL hit.
    Restored,
    /// Some.
    Degraded,
    /// None.
    NotRestored,
    /// SR-O8 (SR-O5): a browser window, closed or killed by the harness
    /// before SessionStore's `initSession` (`StartupProgress::stalled`): the
    /// first window's delayed startup never finished, so the launch neither
    /// restored nor refused the session. Never counted as `NotRestored`.
    Stalled,
    /// SR-O13: not every seeded hit, but SessionStore's restore (`willRestore:
    /// true`, tabs to restore, not thrown) had not had the time to load its
    /// tabs when the harness ended the launch, or finished on a starved host
    /// (`SessionLaunch::slow`: SR-O8's `hook-load`, `sr-o13-load`): neither
    /// restored nor refused, never counted as `NotRestored` / `Degraded`.
    /// The reason and the host's CPU load.
    Slow(String),
    Lockout,
    /// `crashreporter.exe` seen, or a non-zero exit (and not `NoStart`).
    Crashed,
    /// SR-O10: a startup message box other than the lockout's (e.g. the
    /// platform-version check), closed, then an exit by itself before any
    /// browser window, no `crashreporter.exe` (`updater::no_start_box`): the
    /// box text, one line. Label `NO-START`, as `RelaunchVerdict::NoStart`
    /// and `--verify`'s `StartupCheck::NoStart`.
    NoStart(String),
    /// SR-O7: the launch ended at the Troubleshoot Mode prompt (automatic
    /// after too many startup crashes, a restart outside the launched tree,
    /// or requested), closed by the harness (= quit), not continued
    /// (`SessionLaunch::troubleshoot`): the detail. Never `Exited`.
    Troubleshoot(String),
    /// Exited by itself before the harness closed or killed it.
    Exited,
    /// No `firefox.exe` in the tree: nothing launched.
    NoExe,
    /// The launch itself failed (e.g. Windows refused to start the exe).
    NotRun(String),
}

impl StepVerdict {
    pub fn label(&self) -> String {
        match self {
            StepVerdict::Restored => "RESTORED".to_string(),
            StepVerdict::Degraded => "DEGRADED".to_string(),
            StepVerdict::NotRestored => "NOT-RESTORED".to_string(),
            StepVerdict::Stalled => "STALLED".to_string(),
            StepVerdict::Slow(_) => "SLOW".to_string(),
            StepVerdict::Lockout => "LOCKOUT".to_string(),
            StepVerdict::Crashed => "CRASHED".to_string(),
            StepVerdict::NoStart(_) => "NO-START".to_string(),
            StepVerdict::Troubleshoot(_) => "TROUBLESHOOT".to_string(),
            StepVerdict::Exited => "EXITED".to_string(),
            StepVerdict::NoExe => "NO-EXE".to_string(),
            StepVerdict::NotRun(e) => format!("NOT-RUN ({e})"),
        }
    }

    /// The label, with the box text for `NO-START` (SR-O10), for the
    /// per-step lines (the tables keep `label`).
    pub fn text(&self) -> String {
        match self {
            StepVerdict::NoStart(t) => format!("NO-START (message box: {t})"),
            StepVerdict::Troubleshoot(t) => format!("TROUBLESHOOT ({t})"),
            StepVerdict::Stalled => "STALLED (no initSession before the harness ended it: delayed startup never finished, SR-O5)".to_string(),
            StepVerdict::Slow(t) => format!("SLOW (the restore had not loaded every tab when the harness ended the launch, not a failed restore, SR-O13: {t})"),
            v => v.label(),
        }
    }

    /// The launch's own outcome first (lockout, no start, crash, early exit),
    /// then every hit (RESTORED), then a stall (SR-O8), then a slow restore
    /// (SLOW, SR-O13), then the hits.
    pub fn of(r: &SessionLaunch) -> StepVerdict {
        if r.lockout() {
            return StepVerdict::Lockout;
        }
        if let Some(text) = r.no_start() {
            return StepVerdict::NoStart(text);
        }
        if let Some(t) = r.troubleshoot() {
            return StepVerdict::Troubleshoot(t);
        }
        if r.crashreporter || r.exit.is_some_and(|c| c != 0) {
            return StepVerdict::Crashed;
        }
        if !r.killed && r.close_ms.is_none() {
            return StepVerdict::Exited;
        }
        let (got, of) = r.hit_count();
        if got == of && of > 0 {
            return StepVerdict::Restored;
        }
        if r.stalled() {
            return StepVerdict::Stalled;
        }
        if let Some(t) = r.slow() {
            return StepVerdict::Slow(t);
        }
        if got == 0 {
            StepVerdict::NotRestored
        } else {
            StepVerdict::Degraded
        }
    }
}

/// Copy the profile's session files, `prefs.js` (and `Invalidprefs.js`),
/// `sessionCheckpoints.json`, `compatibility.ini` and (SR-O18)
/// `xulstore.json` (the `main-window` entry the next launch reads) to `dst`
/// (mtimes kept by `CopyFileEx`). Returns the relative paths copied.
pub fn copy_session_files(profile: &Path, dst: &Path) -> Result<Vec<String>, String> {
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let mut rels: Vec<String> = [
        "sessionstore.jsonlz4",
        "prefs.js",
        "Invalidprefs.js",
        "sessionCheckpoints.json",
        "compatibility.ini",
        "xulstore.json",
    ]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Ok(rd) = fs::read_dir(profile.join("sessionstore-backups")) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| format!("sessionstore-backups/{}", e.file_name().to_string_lossy()))
            .collect();
        names.sort();
        rels.extend(names);
    }
    let mut copied = Vec::new();
    for rel in rels {
        let src = profile.join(&rel);
        if !src.is_file() {
            continue;
        }
        let to = dst.join(&rel);
        if let Some(p) = to.parent() {
            fs::create_dir_all(p).map_err(|e| format!("create {}: {e}", p.display()))?;
        }
        fs::copy(&src, &to).map_err(|e| format!("copy {} -> {}: {e}", src.display(), to.display()))?;
        copied.push(rel);
    }
    Ok(copied)
}

/// `work/<name>-<n>` for the first `n` >= 1 not taken.
pub fn first_free_dir(work: &Path, name: &str) -> PathBuf {
    (1..).map(|n| work.join(format!("{name}-{n}"))).find(|p| !p.exists()).expect("a free name")
}

// ---------------------------------------------------------------------------
// SR-C1: +nopage and +strip

const PAGE_PREF: &str = "browser.startup.page";
const ONCE_PREF: &str = "browser.sessionstore.resume_session_once";

/// Set (`Some(raw value)`) or remove (`None`) the `user_pref` line of `name`
/// in the prefs file `path`, every other line kept as it is.
pub(crate) fn set_pref_line(path: &Path, name: &str, value: Option<&str>) -> Result<(), String> {
    let text = match fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    // Firefox writes prefs.js with CRLF on Windows (so does the seed).
    let nl = if text.contains("\r\n") || !text.contains('\n') { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        if session::parse_user_pref(line).is_some_and(|(n, _)| n == name) {
            continue;
        }
        out.push_str(line);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(nl);
    }
    if let Some(v) = value {
        let _ = write!(out, "user_pref(\"{name}\", {v});{nl}");
    }
    fs::write(path, out).map_err(|e| format!("write {}: {e}", path.display()))
}

/// `+nopage`: `prefs.js` before the launch, as written for it, as the launch
/// left it, and after the value found was put back.
struct NoPage {
    /// `browser.startup.page` found before the launch (raw; `None` = unset),
    /// the value put back.
    value: Option<String>,
    before: PrefsFile,
    launched: PrefsFile,
    after_launch: Option<PrefsFile>,
    restored: Option<PrefsFile>,
}

fn prefs_state(p: &PrefsFile) -> String {
    if !p.exists {
        return "absent".to_string();
    }
    format!("{} bytes, {PAGE_PREF} = {}", p.size, p.raw(PAGE_PREF).unwrap_or("(unset, default 1)"))
}

impl NoPage {
    /// Save `prefs.js` to `<nodir>/prefs.before.js`, then write page 1.
    fn begin(profile: &Path, nodir: &Path) -> Result<NoPage, String> {
        let user_js = PrefsFile::read(&profile.join("user.js"));
        if let Some(v) = user_js.raw(PAGE_PREF) {
            return Err(format!("+nopage: user.js sets {PAGE_PREF} = {v}, which a prefs.js override would not beat"));
        }
        let prefs = profile.join("prefs.js");
        fs::create_dir_all(nodir).map_err(|e| format!("create {}: {e}", nodir.display()))?;
        if prefs.is_file() {
            fs::copy(&prefs, nodir.join("prefs.before.js")).map_err(|e| format!("copy {}: {e}", prefs.display()))?;
        }
        let before = PrefsFile::read(&prefs);
        let value = before.raw(PAGE_PREF).map(str::to_string);
        set_pref_line(&prefs, PAGE_PREF, Some("1"))?;
        Ok(NoPage { value, before, launched: PrefsFile::read(&prefs), after_launch: None, restored: None })
    }

    /// After the exit: save `prefs.js` to `<nodir>/prefs.after-launch.js`,
    /// then put the value found back (or remove the line if it was unset).
    fn finish(&mut self, profile: &Path, nodir: &Path) -> Result<(), String> {
        let prefs = profile.join("prefs.js");
        if prefs.is_file() {
            fs::copy(&prefs, nodir.join("prefs.after-launch.js")).map_err(|e| format!("copy {}: {e}", prefs.display()))?;
        }
        self.after_launch = Some(PrefsFile::read(&prefs));
        set_pref_line(&prefs, PAGE_PREF, self.value.as_deref())?;
        self.restored = Some(PrefsFile::read(&prefs));
        Ok(())
    }

    fn ok(&self) -> bool {
        self.restored.as_ref().is_some_and(|r| r.raw(PAGE_PREF) == self.value.as_deref())
    }

    fn render(&self, n: usize) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "  +nopage (prefs.js copies in step{n}/nopage/):");
        let _ = writeln!(s, "    before the launch:       {}", prefs_state(&self.before));
        let _ = writeln!(s, "    written for the launch:  {}", prefs_state(&self.launched));
        if let Some(a) = &self.after_launch {
            let shrank = if a.exists && self.launched.exists && a.size < self.launched.size { " (shrank)" } else { "" };
            let _ = writeln!(s, "    as the launch left it:   {}{shrank}", prefs_state(a));
        }
        if let Some(r) = &self.restored {
            let _ = writeln!(
                s,
                "    after putting it back:   {} [{}]",
                prefs_state(r),
                if self.ok() { "ok, the value found is back" } else { "FAIL, not the value found" }
            );
        }
        s
    }
}

/// `+strip` on one session file.
struct StripFile {
    rel: String,
    /// What was removed (empty: nothing to strip, not rewritten).
    removed: Vec<String>,
    /// Decode / parse / write error (the file is left as it is).
    error: Option<String>,
    /// After the strip: no `lastSessionState`, no seeded closed tab / window.
    clean: bool,
    /// Seeded open tabs (not stripped: the launch restored them).
    open_seeded: usize,
}

/// Session files `+strip` never touches: SessionWriter moves the previous
/// clean file to `previous.jsonlz4` and copies the loaded file to
/// `upgrade.jsonlz4-<id>` (`SessionWriter.sys.mjs:195, 270` at 157.0b1), so
/// they hold the previous session even when the launch is a broken tree's.
fn strip_exempt(rel: &str) -> bool {
    rel == "sessionstore-backups/previous.jsonlz4" || rel.starts_with("sessionstore-backups/upgrade.jsonlz4-")
}

/// Any seeded URL (by path) in a tab's `entries`.
fn tab_seeded(tab: &Value) -> bool {
    tab.get("entries")
        .and_then(Value::as_array)
        .is_some_and(|es| es.iter().any(|e| e.get("url").and_then(Value::as_str).is_some_and(|u| seed_path(u).is_some())))
}

/// A `_closedTabs` item (`{state: <tab>, ...}`) or a plain tab.
fn closed_item_seeded(item: &Value) -> bool {
    item.get("state").is_some_and(tab_seeded) || tab_seeded(item)
}

/// Remove the seeded items of the array `obj[key]`; returns how many.
fn retain_unseeded(obj: &mut Value, key: &str) -> usize {
    match obj.get_mut(key).and_then(Value::as_array_mut) {
        Some(a) => {
            let before = a.len();
            a.retain(|t| !closed_item_seeded(t));
            before - a.len()
        }
        None => 0,
    }
}

/// Seeded tabs of the tab groups `obj[key]` removed, emptied groups dropped:
/// (tabs, groups).
fn strip_groups(obj: &mut Value, key: &str) -> (usize, usize) {
    let Some(groups) = obj.get_mut(key).and_then(Value::as_array_mut) else { return (0, 0) };
    let mut tabs = 0;
    let before = groups.len();
    groups.retain_mut(|g| {
        let n = retain_unseeded(g, "tabs");
        tabs += n;
        !(n > 0 && g.get("tabs").and_then(Value::as_array).is_some_and(|a| a.is_empty()))
    });
    (tabs, before - groups.len())
}

/// Strip the seed from a session state (module doc); returns what was removed.
fn strip_state(v: &mut Value) -> Vec<String> {
    let mut removed = Vec::new();
    if v.as_object_mut().and_then(|o| o.remove("lastSessionState")).is_some() {
        removed.push("lastSessionState".to_string());
    }
    let (mut closed_tabs, mut group_tabs, mut groups) = (0, 0, 0);
    if let Some(ws) = v.get_mut("windows").and_then(Value::as_array_mut) {
        for w in ws {
            closed_tabs += retain_unseeded(w, "_closedTabs");
            let (t, g) = strip_groups(w, "closedGroups");
            group_tabs += t;
            groups += g;
        }
    }
    if closed_tabs > 0 {
        removed.push(format!("{closed_tabs} seeded closed tab(s)"));
    }
    if let Some(cw) = v.get_mut("_closedWindows").and_then(Value::as_array_mut) {
        let before = cw.len();
        cw.retain(|w| {
            let any = |k: &str| w.get(k).and_then(Value::as_array).is_some_and(|a| a.iter().any(closed_item_seeded));
            !(any("tabs") || any("_closedTabs"))
        });
        if before > cw.len() {
            removed.push(format!("{} closed window(s) holding seeded tabs", before - cw.len()));
        }
    }
    let (t, g) = strip_groups(v, "savedGroups");
    group_tabs += t;
    groups += g;
    if group_tabs > 0 {
        removed.push(format!("{group_tabs} seeded tab(s) of closed / saved groups ({groups} group(s) emptied and dropped)"));
    }
    removed
}

/// `+strip`: every session file of `profile` written at or after `since`
/// (except `strip_exempt`) loses the seed, its mtime kept. Returns one record
/// per file considered, and the files left alone (with why).
fn strip_session_files(profile: &Path, since: SystemTime) -> (Vec<StripFile>, Vec<String>) {
    let mut rels = vec!["sessionstore.jsonlz4".to_string()];
    if let Ok(rd) = fs::read_dir(profile.join("sessionstore-backups")) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| format!("sessionstore-backups/{}", e.file_name().to_string_lossy()))
            .collect();
        names.sort();
        rels.extend(names);
    }
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for rel in rels {
        let path = profile.join(&rel);
        let Ok(mtime) = fs::metadata(&path).and_then(|m| m.modified()) else { continue };
        let written = mtime >= since;
        if strip_exempt(&rel) {
            skipped.push(format!(
                "{rel} ({}; a move / copy of the previous session)",
                if written { "mtime after the launch start" } else { "mtime before the launch" }
            ));
            continue;
        }
        if !written {
            skipped.push(format!("{rel} (not written by the launch)"));
            continue;
        }
        let mut f = StripFile { rel: rel.clone(), removed: Vec::new(), error: None, clean: false, open_seeded: 0 };
        let parsed = fs::read(&path)
            .map_err(|e| format!("read: {e}"))
            .and_then(|d| session::mozlz4_decode(&d))
            .and_then(|j| serde_json::from_slice::<Value>(&j).map_err(|e| format!("JSON: {e}")));
        match parsed {
            Err(e) => f.error = Some(format!("{e} (left as it is)")),
            Ok(mut v) => {
                f.removed = strip_state(&mut v);
                if !f.removed.is_empty() {
                    let res = serde_json::to_vec(&v)
                        .map_err(|e| format!("JSON: {e}"))
                        .and_then(|j| session::mozlz4_encode(&j))
                        .and_then(|d| fs::write(&path, d).map_err(|e| format!("write: {e}")))
                        .and_then(|()| {
                            fs::File::options()
                                .write(true)
                                .open(&path)
                                .and_then(|h| h.set_modified(mtime))
                                .map_err(|e| format!("restore mtime: {e}"))
                        });
                    if let Err(e) = res {
                        f.error = Some(e);
                    }
                }
                // Re-read: what the next launch will find.
                let after = fs::read(&path)
                    .ok()
                    .and_then(|d| session::mozlz4_decode(&d).ok())
                    .and_then(|j| serde_json::from_slice::<Value>(&j).ok())
                    .map(|v| session::summarize(&v));
                if let Some(sum) = after {
                    f.clean = sum.last_session.is_none() && sum.state.closed_seeded().is_empty();
                    f.open_seeded = sum.state.seeded().len();
                }
            }
        }
        out.push(f);
    }
    (out, skipped)
}

fn render_strip(files: &[StripFile], skipped: &[String]) -> String {
    let mut s = String::from("  +strip (session files written by the launch):\n");
    if files.is_empty() {
        s.push_str("    none written by the launch\n");
    }
    for f in files {
        let what = if f.removed.is_empty() { "nothing to strip".to_string() } else { format!("STRIPPED {}", f.removed.join(", ")) };
        let _ = writeln!(
            s,
            "    {}: {what}{}; after: {}{}",
            f.rel,
            f.error.as_ref().map_or(String::new(), |e| format!(" [error: {e}]")),
            if f.clean { "no lastSessionState, no seeded closed tab/window" } else { "SEED STILL THERE (lastSessionState or closed)" },
            if f.open_seeded > 0 { format!(", {} seeded open tab(s) kept (restored by the launch)", f.open_seeded) } else { String::new() }
        );
    }
    for k in skipped {
        let _ = writeln!(s, "    not stripped: {k}");
    }
    s
}

struct StepRow {
    n: usize,
    text: String,
    verdict: String,
    end: String,
    hits: String,
    pick: String,
    on_disk: String,
    upgrades: String,
    /// SR-O9: `CachePurge::short`, `-` if not launched.
    cache: String,
}

/// `--session-seq` (SR-B3): FROM copied to `<dir>/install` and seeded on
/// `<dir>/ffprofile`, then each step (module doc). `mix` = the `--mix` tree
/// (SR-C1), for `mix` steps. Exit 0 if the seed worked, every step ran and
/// every `+nopage` / `+strip` did its job. SR-E2 `profile_root`: the profile
/// on that volume (`profile_root.rs`), brought home at the end.
#[allow(clippy::too_many_arguments)]
pub fn session_seq(
    dir: &Path,
    from_base: &Path,
    to_base: &Path,
    from_label: &str,
    to_label: &str,
    source: &SeedSource,
    steps: &[SeqStep],
    mix: Option<&Path>,
    profile_root: Option<&ProfileRootSpec>,
) -> Result<ExitCode, String> {
    for s in steps {
        if s.fill.is_some() && profile_root.is_none() {
            return Err(format!("--session-seq step '{}': +free= / +hold= / +unfill need --profile-root", s.text));
        }
        match &s.tree {
            StepTree::Path(p) if !p.is_dir() => {
                return Err(format!("--session-seq step '{}': {} is not a directory", s.text, p.display()));
            }
            // SR-O24: refused before the seed, not at the step's launch.
            StepTree::Path(p) => crate::crash_report::check_install(p, &format!("--session-seq step '{}'", s.text))?,
            StepTree::Mix if mix.is_none() => return Err(format!("--session-seq step '{}': the `mix` tree needs --mix", s.text)),
            _ => {}
        }
    }
    println!("\n== Session sequence (SR-B3) in {} ==", dir.display());
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let run = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    // SR-E2: the profile on the --profile-root volume, the consoles here.
    let mut pvol = match profile_root {
        Some(spec) => {
            session_launch::set_console_dir(dir.to_path_buf());
            Some(ProfileVolume::prepare(spec, &run)?)
        }
        None => None,
    };
    let result = session_seq_run(dir, &run, from_base, to_base, from_label, to_label, source, steps, mix, pvol.as_mut());
    let Some(v) = pvol.as_mut() else { return result };
    let line = v.bring_home(dir);
    print!("\n{line}");
    let rec = dir.join("profile-root.txt");
    fs::write(&rec, v.render()).map_err(|e| format!("write {}: {e}", rec.display()))?;
    println!("Wrote {}", rec.display());
    let summary = dir.join("session-status.txt");
    if summary.exists() {
        let mut text = fs::read_to_string(&summary).map_err(|e| format!("read {}: {e}", summary.display()))?;
        text.push('\n');
        text.push_str(&line);
        fs::write(&summary, text).map_err(|e| format!("write {}: {e}", summary.display()))?;
    }
    match (&v.home, result) {
        (Some(Err(e)), Ok(_)) => Err(format!("--profile-root: the profile was not brought home: {e}")),
        (_, r) => r,
    }
}

#[allow(clippy::too_many_arguments)]
fn session_seq_run(
    dir: &Path,
    run: &str,
    from_base: &Path,
    to_base: &Path,
    from_label: &str,
    to_label: &str,
    source: &SeedSource,
    steps: &[SeqStep],
    mix: Option<&Path>,
    mut pvol: Option<&mut ProfileVolume>,
) -> Result<ExitCode, String> {
    let install = dir.join("install");
    let profile = pvol.as_deref().map_or_else(|| dir.join("ffprofile"), ProfileVolume::profile);
    let mut out = String::new();
    let mut log = |s: String| {
        print!("{s}");
        out.push_str(&s);
    };
    log(format!(
        "SR-B3 session sequence\ndir: {}\nFROM: {from_label} ({})\nTO:   {to_label} ({})\nsteps: {}\n",
        dir.display(),
        from_base.display(),
        to_base.display(),
        steps.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(", ")
    ));
    if let Some(m) = mix {
        log(format!("mix: {} (--mix, SR-C1)\n", m.display()));
    }
    if let Some(v) = pvol.as_deref() {
        log(format!(
            "profile: {} (--profile-root, SR-E2: volume {}, {} free; --fill-profile {}; consoles in {}; \
profile-root.txt)\n",
            profile.display(),
            v.volume,
            mb(v.points[0].1),
            v.spec.fill.map_or("none".to_string(), |f| f.label()),
            dir.display()
        ));
    }

    // The seed: FROM at the same path the steps use.
    updater::copy_tree(from_base, &install)?;
    let seed = seed_from_source(source, &install, &profile, run, from_label)?;
    let seed_txt = seed.render();
    let seed_path_txt = write_seed_records(&seed, dir)?;
    // SR6b-run --seed-pad: the seed's session files padded before anything reads them.
    let pad_lines = match SEED_PAD.get() {
        Some(p) if seed.ok() => Some((p.label(), pad_seed_files(&profile, *p)?)),
        _ => None,
    };
    let seed_copy = copy_session_files(&profile, &dir.join("seed"))?;
    match source {
        SeedSource::Fresh(spec) => log(format!(
            "\n[seed] FROM on a fresh profile, {} URL(s), exit {} (session-seed.txt):\n",
            spec.n,
            spec.exit.label()
        )),
        SeedSource::From(src) => log(format!(
            "\n[seed] carried from {} (--seed-from, SR-E1; seed-from.txt, the original record copied as session-seed.txt):\n",
            src.display()
        )),
    }
    log(seed_txt.lines().map(|l| format!("  {l}\n")).collect());
    if let Some((label, lines)) = &pad_lines {
        log(format!(
            "  --seed-pad {label} (key {SEED_PAD_KEY}, SR6b-run): {}\n",
            if lines.is_empty() { "no session file to pad".to_string() } else { lines.join("; ") }
        ));
    }
    log(format!("  copied to seed/: {}\n", seed_copy.join(", ")));
    let expected = ExpectedSeed { source: format!("from {}", seed_path_txt.display()), ..seed.expected() };
    let summary = dir.join("session-status.txt");
    if !seed.ok() {
        log("\nSession sequence: seed FAILED, steps not run\n".to_string());
        fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
        println!("Wrote {}", summary.display());
        return Ok(ExitCode::FAILURE);
    }
    // SR-E2 --fill-profile: the filler, after the seed.
    if let Some(v) = pvol.as_deref_mut() {
        match v.plant() {
            Ok(Some(line)) => log(format!("\n[profile-root]\n{line}")),
            Ok(None) => {}
            Err(e) => {
                log(format!("\n[profile-root] {e}\nSession sequence: filler FAILED, steps not run\n"));
                fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
                println!("Wrote {}", summary.display());
                return Ok(ExitCode::FAILURE);
            }
        }
    }

    let mut current: PathBuf = from_base.to_path_buf();
    let mut rows: Vec<StepRow> = Vec::new();
    let mut all_ran = true;
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let src: PathBuf = match &step.tree {
            StepTree::From => from_base.to_path_buf(),
            StepTree::To => to_base.to_path_buf(),
            StepTree::Mix => mix.expect("checked above").to_path_buf(),
            StepTree::Path(p) => p.clone(),
        };
        let tree_note = if src == current {
            format!("{} already in place", src.display())
        } else {
            updater::remove_tree_retry(&install)?;
            updater::copy_tree(&src, &install)?;
            current = src.clone();
            format!("copied from {}", src.display())
        };
        let visible = !step.has(StepMod::Headless);
        let mut extra: Vec<&str> = Vec::new();
        if step.has(StepMod::AllowDowngrade) {
            extra.push("--allow-downgrade");
        }
        if step.has(StepMod::Safe) {
            extra.push("-safe-mode");
        }
        log(format!(
            "\n[step {n}] {}: {} launch, exit {}, no URL on the command line; install: {tree_note}\n",
            step.text,
            if visible { "visible" } else { "headless" },
            step.exit.label()
        ));
        let stamp_before = Stamp::read(&profile);
        let label = format!("step{n}-{}", step.label());
        let step_dir = dir.join(format!("step{n}"));
        let launched = install.join("firefox.exe").exists();
        // SR-O14 +pref: user prefs written into prefs.js for good.
        let mut pref_notes: Vec<(String, String, Option<String>)> = Vec::new();
        if launched && !step.prefs.is_empty() {
            let prefs_path = profile.join("prefs.js");
            let user_js = PrefsFile::read(&profile.join("user.js"));
            for (name, value) in &step.prefs {
                if let Some(v) = user_js.raw(name) {
                    return Err(format!("+pref: user.js sets {name} = {v}, which a prefs.js value would not beat"));
                }
                let before = PrefsFile::read(&prefs_path).raw(name).map(str::to_string);
                set_pref_line(&prefs_path, name, Some(value))?;
                log(format!("  +pref {name}: {} -> {value} in prefs.js
", before.as_deref().unwrap_or("(unset)")));
                pref_notes.push((name.clone(), value.clone(), before));
            }
        }
        // SR-C1 +nopage: page 1 in prefs.js for this launch.
        let mut nopage = if step.has(StepMod::NoPage) && launched {
            Some(NoPage::begin(&profile, &step_dir.join("nopage"))?)
        } else {
            None
        };
        let launch_start = SystemTime::now();
        let free_before = pvol.as_deref_mut().map(|v| v.point(&format!("step {n}: before the launch")));
        // SR6b-run: the step's filler level, set just before the spawn.
        type FillSlot = std::sync::Arc<std::sync::Mutex<(Option<String>, Option<profile_root::Hold>, Option<u64>)>>;
        let fill_slot: FillSlot = Default::default();
        let prefs_before = file_stamp(&profile.join("prefs.js"));
        if let (Some(f), Some(v)) = (step.fill, pvol.as_deref()) {
            if launched {
                let (parent, cluster, slot) = (v.parent.clone(), v.cluster, fill_slot.clone());
                session_launch::set_pre_spawn(Box::new(move || {
                    let note = match f {
                        StepFill::Unfill => {
                            let was = profile_root::unfill(&parent)?;
                            slot.lock().unwrap_or_else(|e| e.into_inner()).2 =
                                updater::volume_space(&parent).ok().map(|(free, _, _)| free);
                            format!("+unfill: filler of {was} bytes deleted")
                        }
                        StepFill::Free(left) | StepFill::Hold(left) => {
                            let (size, after) = profile_root::set_free(&parent, cluster, left)?;
                            slot.lock().unwrap_or_else(|e| e.into_inner()).2 = Some(after);
                            if let StepFill::Hold(_) = f {
                                slot.lock().unwrap_or_else(|e| e.into_inner()).1 =
                                    Some(profile_root::Hold::start(&parent, cluster, left)?);
                            }
                            format!("+{}: filler {size} bytes, {after} bytes free at the spawn", f.label())
                        }
                    };
                    slot.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(note);
                    Ok(())
                }));
            }
        }
        let mut console: Option<PathBuf> = None;
        let mut click_note: Option<String> = None;
        // SR-O9 +purge: MOZ_PURGE_CACHES=1 for this launch only.
        if step.has(StepMod::Purge) && launched {
            session_launch::set_purge_next();
        }
        let mut cache = "-".to_string();
        let (verdict, hits, end) = if !launched {
            log("  install\\firefox.exe absent: not launched\n".to_string());
            (StepVerdict::NoExe, "-".to_string(), "-".to_string())
        } else {
            match session_launch::session_launch(&install, &profile, &[], &seed.urls, step.exit, visible, &label, &extra, step.click.as_ref()) {
                Ok(r) => {
                    log(r.render());
                    console = Some(r.console.clone());
                    cache = r.cache.short().to_string();
                    // SR-F1 +click: in the summary; a click that did not work fails the run.
                    if let Some(name) = &r.click_requested {
                        let note = match &r.click {
                            Some(c) if c.ok() => format!("click '{}' ok", c.clicked.as_deref().unwrap_or(name)),
                            Some(_) => format!("click '{name}' FAILED"),
                            None => format!("click '{name}' no target"),
                        };
                        // SR-O16: the second click after `Open`.
                        let note = match (&r.then_click_requested, &r.then_click) {
                            (Some(t), Some(c)) if c.ok() => {
                                format!("{note}, then '{}' ok", c.clicked.as_deref().unwrap_or(t))
                            }
                            (Some(t), Some(_)) => format!("{note}, then '{t}' FAILED"),
                            (Some(t), None) => format!("{note}, then '{t}' no target"),
                            (None, _) => note,
                        };
                        all_ran &= r.click_ok();
                        click_note = Some(note);
                    }
                    let (got, of) = r.hit_count();
                    (StepVerdict::of(&r), format!("{got}/{of}"), r.end_label())
                }
                Err(e) => {
                    all_ran = false;
                    log(format!("  launch error: {e}\n"));
                    (StepVerdict::NotRun(e), "-".to_string(), "-".to_string())
                }
            }
        };
        // SR6b-run: the hold stopped, the level recorded (a launch that never
        // spawned leaves the hook armed: disarm it).
        let mut mod_notes: Vec<String> = click_note.into_iter().collect();
        if step.fill.is_some() {
            session_launch::clear_pre_spawn();
            let (note, hold, at_spawn) = {
                let mut g = fill_slot.lock().unwrap_or_else(|e| e.into_inner());
                (g.0.take(), g.1.take(), g.2.take())
            };
            if let (Some(v), Some(free), Some(f)) = (pvol.as_deref_mut(), at_spawn, step.fill) {
                v.points.push((format!("step {n}: at the spawn (+{})", f.label()), free));
            }
            match &note {
                Some(t) => log(format!("  {t}\n")),
                None => log("  filler level not applied (no spawn)\n".to_string()),
            }
            if let Some(h) = hold {
                let st = h.finish();
                log(st.render());
                mod_notes.push(format!("hold {} min {}", st.target, st.min_free));
            } else if let Some(f) = step.fill {
                mod_notes.push(f.label());
            }
        }
        if launched {
            let after = file_stamp(&profile.join("prefs.js"));
            log(format!(
                "  prefs.js: {} (before {}, after {})\n",
                if after == prefs_before { "NOT rewritten by the launch" } else { "rewritten by the launch" },
                prefs_before.as_deref().unwrap_or("absent"),
                after.as_deref().unwrap_or("absent")
            ));
            let tmp = leftover_tmp(&profile);
            if !tmp.is_empty() {
                log(format!("  leftover temp files: {}\n", tmp.join(", ")));
            }
        }
        // SR-C1 +strip, then +nopage's value put back (the launch has exited).
        if step.has(StepMod::Strip) && launched {
            let (files, skipped) = strip_session_files(&profile, launch_start);
            log(render_strip(&files, &skipped));
            let stripped = files.iter().filter(|f| !f.removed.is_empty()).count();
            let ok = files.iter().all(|f| f.error.is_none() && f.clean);
            all_ran &= ok;
            mod_notes.push(format!("strip {stripped}/{}{}", files.len(), if ok { "" } else { " FAIL" }));
        }
        // SR-O14 +pref: what the launch left of each written pref (Firefox
        // drops a user pref equal to its default when it saves prefs.js).
        if !pref_notes.is_empty() {
            let after = PrefsFile::read(&profile.join("prefs.js"));
            let mut kept = 0;
            for (name, value, _) in &pref_notes {
                let now = after.raw(name);
                if now == Some(value.as_str()) {
                    kept += 1;
                }
                log(format!(
                    "  +pref {name}: {} after the launch{}
",
                    now.unwrap_or("(unset)"),
                    match now {
                        Some(v) if v == value => "",
                        Some(_) => " (CHANGED by the launch)",
                        None => " (dropped: equal to the default, or cleared)",
                    }
                ));
            }
            mod_notes.push(format!("pref {kept}/{} kept", pref_notes.len()));
        }
        if let Some(np) = nopage.as_mut() {
            np.finish(&profile, &step_dir.join("nopage"))?;
            log(np.render(n));
            all_ran &= np.ok();
            mod_notes.push(format!("nopage {}", if np.ok() { "ok" } else { "FAIL" }));
        }
        // SR-E2: the free space around the launch, and its write failures.
        if let (Some(v), Some(before)) = (pvol.as_deref_mut(), free_before) {
            let after = v.point(&format!("step {n}: after the launch"));
            log(format!("  profile volume free: {} before the launch, {} after\n", mb(before), mb(after)));
            if let Some(c) = &console {
                let text = fs::read(c).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                mod_notes.push(format!("{} write-fail line(s)", profile_root::write_failure_lines(&text).len()));
                log(profile_root::render_write_failures(c, 40));
            }
        }
        let stamp_after = Stamp::read(&profile);
        let st = |s: &Option<Stamp>| s.as_ref().map_or("(none)".to_string(), |s| s.to_string());
        log(format!("  verdict: {} (seeded marker hits {hits})\n", verdict.text()));
        log(format!("  stamp: {} -> {}\n", st(&stamp_before), st(&stamp_after)));
        let prefs = PrefsFile::read(&profile.join("prefs.js"));
        log(format!(
            "  prefs.js homepage_override: mstone {}, buildID {}\n",
            prefs.raw("browser.startup.homepage_override.mstone").unwrap_or("(unset)"),
            prefs.raw("browser.startup.homepage_override.buildID").unwrap_or("(unset)")
        ));
        let ps = ProfileSessions::read(&profile);
        log(ps.report(&expected).lines().map(|l| format!("  {l}\n")).collect());
        let copied = copy_session_files(&profile, &step_dir)?;
        log(format!("  copied to step{n}/: {}\n", copied.join(", ")));
        let upgrades: Vec<String> = ps.files.iter().filter_map(|f| f.upgrade_id()).map(str::to_string).collect();
        rows.push(StepRow {
            n,
            text: step.text.clone(),
            verdict: verdict.label(),
            end: if mod_notes.is_empty() { end } else { format!("{end}; {}", mod_notes.join(", ")) },
            hits,
            pick: ps.load_pick().map_or("none".to_string(), |f| f.key.clone()),
            on_disk: ps.verdict(&expected).to_string(),
            upgrades: if upgrades.is_empty() { "none".to_string() } else { upgrades.join(" ") },
            cache,
        });
    }

    let mut t = String::from(
        "\nSummary (verdict = the launch; end = how it ended, then +strip files stripped / written and +nopage; \
load pick / seed on disk = the files after it; cache = the startup cache (SR-O9): purge = +purge, purge(env) = \
MOZ_PURGE_CACHES inherited from the harness's environment, ff-purged = invalidated by Firefox itself, kept):\n",
    );
    let _ = writeln!(
        t,
        "  step  {:<28} {:<14} {:<6} {:<30} {:<10} {:<16} {:<40} upgrade backups",
        "step", "verdict", "hits", "end", "cache", "load pick", "seed on disk"
    );
    for r in &rows {
        let _ = writeln!(
            t,
            "  {:<5} {:<28} {:<14} {:<6} {:<30} {:<10} {:<16} {:<40} {}",
            r.n, r.text, r.verdict, r.hits, r.end, r.cache, r.pick, r.on_disk, r.upgrades
        );
    }
    let _ = writeln!(
        t,
        "\nSession sequence: {}",
        if all_ran { "every step ran" } else { "some step(s) did not run, or a +nopage / +strip failed" }
    );
    log(t);
    fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
    println!("Wrote {}", summary.display());
    Ok(if all_ran { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

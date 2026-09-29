//! SR-B3: a seeded session profile (`--seed-session`) and a race-free,
//! updater-free launch sequence on it (`--session-seq`), like `--swap-test`.
//!
//! Seed: a fresh session profile (`session_launch::new_session_profile`), its
//! `prefs.js` written before the first launch (`browser.startup.page`,
//! optionally `browser.sessionstore.resume_session_once`, and FROM's
//! `browser.startup.homepage_override.mstone` / `.buildID`: see
//! `SEED_MSTONE_NOTE`), then FROM launched visible with N session-marker URLs
//! and ended `Clean` (or `KillAfterWrite`). `session-seed.txt` records it.
//!
//! Sequence: each step copies its tree (`from`, `to` or a path) to the same
//! `<dir>/install` (an update in place), launches it on the seeded profile
//! with no URL (the seed must come back from the session files), and records
//! the marker hits, a verdict, the SR-B1 report and a copy of the profile's
//! session files in `<dir>/step<N>/`. Everything goes to `session-status.txt`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::mar::read_ini_value;
use crate::profile::Stamp;
use crate::session::{seed_path, ExpectedSeed, PrefsFile, ProfileSessions};
use crate::session_launch::{self, SessionExit, SessionLaunch};
use crate::updater;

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
    /// `--resume-session-once`: `browser.sessionstore.resume_session_once = true`.
    pub resume_session_once: bool,
    /// `--seed-exit clean|kill`.
    pub exit: SessionExit,
}

/// What the seed did (`session-seed.txt`).
pub struct SeedInfo {
    pub profile: PathBuf,
    pub urls: Vec<String>,
    pub port: u16,
    pub from_label: String,
    pub from_stamp: Stamp,
    pub milestone: String,
    pub prefs_js: String,
    pub launch: SessionLaunch,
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

    /// `session-seed.txt` (SR-B1's `read_seed_file` takes every seeded URL in it).
    pub fn render(&self) -> String {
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
        let _ = writeln!(s, "exit mode: {}", self.launch.exit_mode.label());
        let _ = writeln!(s, "prefs.js written before the first launch:");
        for l in self.prefs_js.lines().filter(|l| l.starts_with("user_pref")) {
            let _ = writeln!(s, "  {l}");
        }
        let _ = writeln!(s, "  ({SEED_MSTONE_NOTE})");
        let _ = writeln!(s, "URLs ({}):", self.urls.len());
        for u in &self.urls {
            let _ = writeln!(s, "  {u}");
        }
        s.push_str(&self.launch.render());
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
}

/// The seed's `prefs.js` (before the first launch).
fn seed_prefs_js(spec: &SeedSpec, milestone: &str, build_id: &str) -> String {
    let mut js = format!("{SEED_PREFS_HEAD}\r\n");
    let _ = write!(js, "user_pref(\"browser.startup.page\", {});\r\n", spec.startup_page);
    if spec.resume_session_once {
        js.push_str("user_pref(\"browser.sessionstore.resume_session_once\", true);\r\n");
    }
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
    let launch = session_launch::session_launch(install, profile, &urls, &urls, spec.exit, true, &label, &[])?;

    let expected: BTreeSet<String> = urls.iter().filter_map(|u| seed_path(u)).collect();
    let ps = ProfileSessions::read(profile);
    let (hit, of) = launch.hit_count();
    let mut checks = vec![(format!("{hit} marker hit(s) of {of}"), hit == of)];
    let crashed = ps.checkpoints.as_ref().map(|c| c.crashed());
    match spec.exit {
        SessionExit::Clean => {
            checks.push(("clean exit (exit 0)".to_string(), launch.exit == Some(0) && launch.clean_exit_failed.is_none()));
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
    let page = ps.prefs.raw("browser.startup.page").map(str::trim).map(str::to_string);
    // A value equal to the default (1) is not written back by Firefox (SR-B2).
    let page_ok = page.as_deref() == Some(spec.startup_page.to_string().as_str()) || (spec.startup_page == 1 && page.is_none());
    checks.push((
        format!("prefs.js browser.startup.page = {} after the seed (found {})", spec.startup_page, page.as_deref().unwrap_or("(unset)")),
        page_ok,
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
        launch,
        checks,
        report: String::new(),
    };
    let report = ps.report(&info.expected());
    Ok(SeedInfo { report, ..info })
}

// ---------------------------------------------------------------------------
// --session-seq

/// A step's tree. SR-C1 adds `mix`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepTree {
    From,
    To,
    /// An install directory (e.g. a snapshot's `install/`).
    Path(PathBuf),
}

/// A step modifier. SR-C1 adds `nopage` and `strip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepMod {
    Headless,
    AllowDowngrade,
}

impl StepMod {
    fn label(self) -> &'static str {
        match self {
            StepMod::Headless => "headless",
            StepMod::AllowDowngrade => "allow-downgrade",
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
}

impl SeqStep {
    pub fn parse(s: &str) -> Result<SeqStep, String> {
        // The last ':' separates the tree from the exit (a path may hold `D:`).
        let (tree, rest) = s.rsplit_once(':').ok_or_else(|| format!("step '{s}': expected <tree>:<exit>[+<mod>...]"))?;
        let tree = match tree {
            "from" => StepTree::From,
            "to" => StepTree::To,
            "mix" => return Err(format!("step '{s}': the `mix` tree comes with --mix (SR-C1)")),
            "" => return Err(format!("step '{s}': empty tree")),
            p => StepTree::Path(PathBuf::from(p)),
        };
        let mut parts = rest.split('+');
        let exit = SessionExit::parse(parts.next().unwrap_or("")).map_err(|e| format!("step '{s}': {e}"))?;
        let mut mods = Vec::new();
        for m in parts {
            let m = match m {
                "headless" => StepMod::Headless,
                "allow-downgrade" => StepMod::AllowDowngrade,
                "nopage" | "strip" => return Err(format!("step '{s}': +{m} comes with SR-C1")),
                _ => return Err(format!("step '{s}': unknown mod '+{m}' (headless, allow-downgrade)")),
            };
            if !mods.contains(&m) {
                mods.push(m);
            }
        }
        if mods.contains(&StepMod::Headless) && exit == SessionExit::Clean {
            return Err(format!("step '{s}': +headless needs a kill or wait<secs> exit (a clean exit needs a window)"));
        }
        Ok(SeqStep { text: s.to_string(), tree, exit, mods })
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
            StepTree::Path(_) => "path".to_string(),
        };
        let mut l = format!("{tree}-{}", self.exit.label());
        for m in &self.mods {
            l.push('-');
            l.push_str(m.label());
        }
        l
    }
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
    Lockout,
    /// `crashreporter.exe` seen, or a non-zero exit.
    Crashed,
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
            StepVerdict::Lockout => "LOCKOUT".to_string(),
            StepVerdict::Crashed => "CRASHED".to_string(),
            StepVerdict::Exited => "EXITED".to_string(),
            StepVerdict::NoExe => "NO-EXE".to_string(),
            StepVerdict::NotRun(e) => format!("NOT-RUN ({e})"),
        }
    }

    /// The launch's own outcome first (lockout, crash, early exit), then the hits.
    pub fn of(r: &SessionLaunch) -> StepVerdict {
        if r.lockout() {
            return StepVerdict::Lockout;
        }
        if r.crashreporter || r.exit.is_some_and(|c| c != 0) {
            return StepVerdict::Crashed;
        }
        if !r.killed && r.close_ms.is_none() {
            return StepVerdict::Exited;
        }
        match r.hit_count() {
            (got, of) if got == of && of > 0 => StepVerdict::Restored,
            (0, _) => StepVerdict::NotRestored,
            _ => StepVerdict::Degraded,
        }
    }
}

/// Copy the profile's session files, `prefs.js` (and `Invalidprefs.js`),
/// `sessionCheckpoints.json` and `compatibility.ini` to `dst` (mtimes kept by
/// `CopyFileEx`). Returns the relative paths copied.
pub fn copy_session_files(profile: &Path, dst: &Path) -> Result<Vec<String>, String> {
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let mut rels: Vec<String> = ["sessionstore.jsonlz4", "prefs.js", "Invalidprefs.js", "sessionCheckpoints.json", "compatibility.ini"]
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

struct StepRow {
    n: usize,
    text: String,
    verdict: String,
    hits: String,
    pick: String,
    on_disk: String,
    upgrades: String,
}

/// `--session-seq` (SR-B3): FROM copied to `<dir>/install` and seeded on
/// `<dir>/ffprofile`, then each step (module doc). Exit 0 if the seed worked
/// and every step ran.
pub fn session_seq(
    dir: &Path,
    from_base: &Path,
    to_base: &Path,
    from_label: &str,
    to_label: &str,
    spec: &SeedSpec,
    steps: &[SeqStep],
) -> Result<ExitCode, String> {
    for s in steps {
        if let StepTree::Path(p) = &s.tree {
            if !p.is_dir() {
                return Err(format!("--session-seq step '{}': {} is not a directory", s.text, p.display()));
            }
        }
    }
    println!("\n== Session sequence (SR-B3) in {} ==", dir.display());
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let install = dir.join("install");
    let profile = dir.join("ffprofile");
    let run = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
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

    // The seed: FROM at the same path the steps use.
    updater::copy_tree(from_base, &install)?;
    let seed = seed_profile(&install, &profile, &run, spec, from_label)?;
    let seed_txt = seed.render();
    let seed_path_txt = dir.join("session-seed.txt");
    fs::write(&seed_path_txt, &seed_txt).map_err(|e| format!("write {}: {e}", seed_path_txt.display()))?;
    let seed_copy = copy_session_files(&profile, &dir.join("seed"))?;
    log(format!("\n[seed] FROM on a fresh profile, {} URL(s), exit {} (session-seed.txt):\n", spec.n, spec.exit.label()));
    log(seed_txt.lines().map(|l| format!("  {l}\n")).collect());
    log(format!("  copied to seed/: {}\n", seed_copy.join(", ")));
    let expected = ExpectedSeed { source: format!("from {}", seed_path_txt.display()), ..seed.expected() };
    let summary = dir.join("session-status.txt");
    if !seed.ok() {
        log("\nSession sequence: seed FAILED, steps not run\n".to_string());
        fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
        println!("Wrote {}", summary.display());
        return Ok(ExitCode::FAILURE);
    }

    let mut current: PathBuf = from_base.to_path_buf();
    let mut rows: Vec<StepRow> = Vec::new();
    let mut all_ran = true;
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let src: PathBuf = match &step.tree {
            StepTree::From => from_base.to_path_buf(),
            StepTree::To => to_base.to_path_buf(),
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
        log(format!(
            "\n[step {n}] {}: {} launch, exit {}, no URL on the command line; install: {tree_note}\n",
            step.text,
            if visible { "visible" } else { "headless" },
            step.exit.label()
        ));
        let stamp_before = Stamp::read(&profile);
        let label = format!("step{n}-{}", step.label());
        let (verdict, hits) = if !install.join("firefox.exe").exists() {
            log("  install\\firefox.exe absent: not launched\n".to_string());
            (StepVerdict::NoExe, "-".to_string())
        } else {
            match session_launch::session_launch(&install, &profile, &[], &seed.urls, step.exit, visible, &label, &extra) {
                Ok(r) => {
                    log(r.render());
                    let (got, of) = r.hit_count();
                    (StepVerdict::of(&r), format!("{got}/{of}"))
                }
                Err(e) => {
                    all_ran = false;
                    log(format!("  launch error: {e}\n"));
                    (StepVerdict::NotRun(e), "-".to_string())
                }
            }
        };
        let stamp_after = Stamp::read(&profile);
        let st = |s: &Option<Stamp>| s.as_ref().map_or("(none)".to_string(), |s| s.to_string());
        log(format!("  verdict: {} (seeded marker hits {hits})\n", verdict.label()));
        log(format!("  stamp: {} -> {}\n", st(&stamp_before), st(&stamp_after)));
        let prefs = PrefsFile::read(&profile.join("prefs.js"));
        log(format!(
            "  prefs.js homepage_override: mstone {}, buildID {}\n",
            prefs.raw("browser.startup.homepage_override.mstone").unwrap_or("(unset)"),
            prefs.raw("browser.startup.homepage_override.buildID").unwrap_or("(unset)")
        ));
        let ps = ProfileSessions::read(&profile);
        log(ps.report(&expected).lines().map(|l| format!("  {l}\n")).collect());
        let copied = copy_session_files(&profile, &dir.join(format!("step{n}")))?;
        log(format!("  copied to step{n}/: {}\n", copied.join(", ")));
        let upgrades: Vec<String> = ps.files.iter().filter_map(|f| f.upgrade_id()).map(str::to_string).collect();
        rows.push(StepRow {
            n,
            text: step.text.clone(),
            verdict: verdict.label(),
            hits,
            pick: ps.load_pick().map_or("none".to_string(), |f| f.key.clone()),
            on_disk: ps.verdict(&expected).to_string(),
            upgrades: if upgrades.is_empty() { "none".to_string() } else { upgrades.join(" ") },
        });
    }

    let mut t = String::from("\nSummary (verdict = the launch; load pick / seed on disk = the files after it):\n");
    let _ = writeln!(t, "  step  {:<24} {:<14} {:<6} {:<16} {:<40} upgrade backups", "step", "verdict", "hits", "load pick", "seed on disk");
    for r in &rows {
        let _ = writeln!(t, "  {:<5} {:<24} {:<14} {:<6} {:<16} {:<40} {}", r.n, r.text, r.verdict, r.hits, r.pick, r.on_disk, r.upgrades);
    }
    let _ = writeln!(t, "\nSession sequence: {}", if all_ran { "every step ran" } else { "some step(s) did not run" });
    log(t);
    fs::write(&summary, &out).map_err(|e| format!("write {}: {e}", summary.display()))?;
    println!("Wrote {}", summary.display());
    Ok(if all_ran { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

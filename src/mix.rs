//! SR-C1: `--mix FILE,...`, a mixed-version tree built on purpose (no
//! updater, no race): the FROM reference tree with the listed files taken
//! from TO (copied, or deleted when TO has no such file), in
//! `work/mix-<from>-<to>-<hash8>/install/` (`hash8` = the expanded file
//! list's sha256). The content classifier proves the mix (`file-status.txt`,
//! checks in `mix.txt`); a mix dir whose `mix.txt` exists and whose tree
//! still classifies as the mix is reused.
//!
//! `binaries` = every file that differs between FROM and TO except `omni.ja`
//! and `browser/omni.ja` ("`xul.dll` with its dependents"; it includes
//! `application.ini` / `platform.ini`, so the mix stamps as TO).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::manifest::{bytes_to_hex, hash_bytes, Manifest, TreeReport};
use crate::updater;

/// The `binaries` shorthand leaves these at FROM.
const NOT_BINARIES: [&str; 2] = ["omni.ja", "browser\\omni.ja"];

/// A built (or reused) mix.
pub struct MixInfo {
    pub dir: PathBuf,
    /// The tree: `<dir>/install`.
    pub install: PathBuf,
    /// Manifest keys (`\`-separated) taken from TO, sorted.
    pub files: Vec<String>,
    pub reused: bool,
    pub report: TreeReport,
    pub checks: Vec<(String, bool)>,
}

impl MixInfo {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|(_, ok)| *ok)
    }

    pub fn render(&self, given: &[String], from_label: &str, to_label: &str) -> String {
        let r = &self.report;
        let mut s = String::new();
        let _ = writeln!(s, "SR-C1 mix: {}", if self.ok() { "OK" } else { "FAILED" });
        let _ = writeln!(s, "tree: {}{}", self.install.display(), if self.reused { " (reused)" } else { " (built)" });
        let _ = writeln!(s, "FROM {from_label}, with {} file(s) taken from TO {to_label} (--mix {}):", self.files.len(), given.join(","));
        for f in &self.files {
            let _ = writeln!(s, "  {f}");
        }
        let _ = writeln!(
            s,
            "classified (file-status.txt): {} at TO, {} at FROM, {} identical in both, {} matches neither, {} missing",
            r.updated.len(),
            r.stale.len(),
            r.unchanged.len(),
            r.corrupt.len(),
            r.destroyed.len()
        );
        let _ = writeln!(s, "checks:");
        for (what, ok) in &self.checks {
            let _ = writeln!(s, "  [{}] {what}", if *ok { "ok" } else { "FAIL" });
        }
        s
    }
}

/// The manifest keys `--mix` names: `binaries` expanded, each name matched
/// case-insensitively (`/` or `\`) against the FROM and TO keys.
pub fn expand(given: &[String], from: &Manifest, to: &Manifest) -> Result<Vec<String>, String> {
    let keys: Vec<&String> = {
        let mut k: Vec<&String> = from.files.keys().chain(to.files.keys()).collect();
        k.sort();
        k.dedup();
        k
    };
    let mut out: Vec<String> = Vec::new();
    for g in given {
        if g == "binaries" {
            for k in &keys {
                if from.files.get(*k) != to.files.get(*k) && !NOT_BINARIES.iter().any(|n| k.eq_ignore_ascii_case(n)) {
                    out.push((*k).clone());
                }
            }
            continue;
        }
        let want = g.replace('/', "\\");
        let k = keys
            .iter()
            .find(|k| k.eq_ignore_ascii_case(&want))
            .ok_or_else(|| format!("--mix {g}: not a file of the FROM or TO tree"))?;
        out.push((*k).clone());
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err("--mix: no file to take from TO".to_string());
    }
    Ok(out)
}

/// The checks that prove the mix: every listed file at TO (or identical in
/// both), every other file at FROM (or identical), nothing corrupt or missing.
fn mix_checks(report: &TreeReport, files: &[String]) -> Vec<(String, bool)> {
    let listed = |f: &String| files.iter().any(|x| x.eq_ignore_ascii_case(f));
    let bad_listed: Vec<&String> = report.stale.iter().filter(|f| listed(f)).collect();
    let not_listed: Vec<&String> = report.updated.iter().filter(|f| !listed(f)).collect();
    let fmt = |v: &[&String]| if v.is_empty() { String::new() } else { format!(": {}", v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")) };
    vec![
        (format!("every listed file at TO or identical in both{}", fmt(&bad_listed)), bad_listed.is_empty()),
        (format!("every other file at FROM or identical in both{}", fmt(&not_listed)), not_listed.is_empty()),
        (
            format!("nothing matches neither or is missing ({} / {})", report.corrupt.len(), report.destroyed.len()),
            report.corrupt.is_empty() && report.destroyed.is_empty(),
        ),
    ]
}

/// Build (or reuse) the mix of `files` (manifest keys, from `expand`) in
/// `work/mix-<from_name>-<to_name>-<hash8>/`.
#[allow(clippy::too_many_arguments)]
pub fn build_mix(
    work: &Path,
    from_name: &str,
    to_name: &str,
    from_base: &Path,
    to_base: &Path,
    from_m: &Manifest,
    to_m: &Manifest,
    files: &[String],
    given: &[String],
    from_label: &str,
    to_label: &str,
) -> Result<MixInfo, String> {
    let hash8: String = bytes_to_hex(&hash_bytes(files.join("\n").as_bytes()).sha256).chars().take(8).collect();
    let dir = work.join(format!("mix-{from_name}-{to_name}-{hash8}"));
    let install = dir.join("install");
    let marker = dir.join("mix.txt");
    let mut reused = false;
    if marker.is_file() && install.is_dir() {
        let report = from_m.classify(to_m, &install, true, &[])?;
        if mix_checks(&report, files).iter().all(|(_, ok)| *ok) {
            reused = true;
        } else {
            println!("  {}: no longer the mix, rebuilding", install.display());
        }
    }
    if !reused {
        updater::remove_tree_retry(&dir)?;
        updater::copy_tree(from_base, &install)?;
        for f in files {
            let rel = f.replace('\\', "/");
            let dst = install.join(&rel);
            if to_m.files.contains_key(f) {
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p).map_err(|e| format!("create {}: {e}", p.display()))?;
                }
                let src = to_base.join(&rel);
                fs::copy(&src, &dst).map_err(|e| format!("copy {} -> {}: {e}", src.display(), dst.display()))?;
            } else if dst.exists() {
                fs::remove_file(&dst).map_err(|e| format!("remove {} (not in TO): {e}", dst.display()))?;
            }
        }
    }
    let report = from_m.classify(to_m, &install, true, &[])?;
    let checks = mix_checks(&report, files);
    report.write_summary(&dir.join("file-status.txt"), from_label, to_label)?;
    let info = MixInfo { dir: dir.clone(), install, files: files.to_vec(), reused, report, checks };
    // mix.txt last: its presence marks a complete build.
    if info.ok() {
        fs::write(&marker, info.render(given, from_label, to_label)).map_err(|e| format!("write {}: {e}", marker.display()))?;
    } else {
        let _ = fs::remove_file(&marker);
    }
    Ok(info)
}

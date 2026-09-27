//! Download URLs for release and nightly MAR assets and a small downloader.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Duration;

/// Platforms this harness supports (it launches Windows `.exe`s).
pub const VALID_PLATFORMS: [&str; 3] = ["win64", "win32", "win64-aarch64"];

pub fn build_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent("bug1681745-repro")
        .timeout_connect(Duration::from_secs(30))
        .build()
}

/// Directory holding `version`'s update MARs: `releases/<version>/update/<plat>/en-US`,
/// or, with `candidates = Some(N)`, the release candidate
/// `candidates/<version>-candidates/build<N>/update/<plat>/en-US` (published
/// there days before `releases/`).
fn update_dir(version: &str, platform: &str, candidates: Option<u32>) -> String {
    match candidates {
        None => format!("https://ftp.mozilla.org/pub/firefox/releases/{version}/update/{platform}/en-US"),
        Some(n) => format!(
            "https://ftp.mozilla.org/pub/firefox/candidates/{version}-candidates/build{n}/update/{platform}/en-US"
        ),
    }
}

/// e.g. `https://ftp.mozilla.org/pub/firefox/releases/153.0/update/win64/en-US/firefox-152.0.6-153.0.partial.mar`
/// (`candidates`: see `update_dir`; the partial lives beside the TO complete MAR).
pub fn partial_mar_url(from: &str, to: &str, platform: &str, candidates: Option<u32>) -> String {
    format!("{}/firefox-{from}-{to}.partial.mar", update_dir(to, platform, candidates))
}

/// e.g. `https://ftp.mozilla.org/pub/firefox/releases/152.0.6/update/win64/en-US/firefox-152.0.6.complete.mar`
pub fn complete_mar_url(version: &str, platform: &str, candidates: Option<u32>) -> String {
    format!("{}/firefox-{version}.complete.mar", update_dir(version, platform, candidates))
}

pub fn validate_build_id(s: &str) -> Result<(), String> {
    if s.len() != 14 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid build ID: '{s}' (expected 14-digit timestamp like 20260728214328)"
        ));
    }
    Ok(())
}

/// `20260728214328` → `2026-07-28-21-43-28-mozilla-central`
fn build_id_to_dir(build_id: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}-{}-mozilla-central",
        &build_id[0..4],
        &build_id[4..6],
        &build_id[6..8],
        &build_id[8..10],
        &build_id[10..12],
        &build_id[12..14],
    )
}

/// e.g. `https://ftp.mozilla.org/pub/firefox/nightly/2026/07/2026-07-28-21-43-28-mozilla-central/firefox-155.0a1.en-US.win64.complete.mar`
pub fn nightly_complete_mar_url(build_id: &str, version: &str, platform: &str) -> String {
    let dir = build_id_to_dir(build_id);
    format!(
        "https://ftp.mozilla.org/pub/firefox/nightly/{}/{}/{dir}/\
         firefox-{version}.en-US.{platform}.complete.mar",
        &build_id[0..4],
        &build_id[4..6],
    )
}

/// e.g. `https://ftp.mozilla.org/pub/firefox/nightly/partials/2026/07/2026-07-28-21-43-28-mozilla-central/firefox-mozilla-central-155.0a1-win64-en-US-20260728095222-20260728214328.partial.mar`
/// (`to_version`: the TO build's version, which names the partial across a
/// merge day too, e.g. `...-158.0a1-win64-en-US-<157.0a1 id>-<158.0a1 id>...`).
/// The server keeps nightly partials for a few weeks only.
pub fn nightly_partial_mar_url(
    from_id: &str,
    to_id: &str,
    to_version: &str,
    platform: &str,
) -> String {
    let dir = build_id_to_dir(to_id);
    format!(
        "https://ftp.mozilla.org/pub/firefox/nightly/partials/{}/{}/{dir}/\
         firefox-mozilla-central-{to_version}-{platform}-en-US-{from_id}-{to_id}.partial.mar",
        &to_id[0..4],
        &to_id[4..6],
    )
}

/// Download `url` to `dest`, skipping if `dest` already exists and is non-empty.
pub fn download(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::metadata(dest) {
        if meta.len() > 0 {
            println!("  cached: {} ({} bytes)", dest.display(), meta.len());
            return Ok(());
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }

    println!("  downloading {url}");
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("GET {url}: {e}"))?;
    let mut reader = resp.into_reader();

    let tmp = dest.with_extension("part");
    let mut out = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let n = io::copy(&mut reader, &mut out).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(out);
    fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", tmp.display()))?;
    println!("  saved {} ({n} bytes)", dest.display());
    Ok(())
}

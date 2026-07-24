//! Download URLs for release MAR assets and a small downloader.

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

/// e.g. `https://ftp.mozilla.org/pub/firefox/releases/153.0/update/win64/en-US/firefox-152.0.6-153.0.partial.mar`
pub fn partial_mar_url(from: &str, to: &str, platform: &str) -> String {
    format!(
        "https://ftp.mozilla.org/pub/firefox/releases/{to}/update/{platform}/en-US/\
         firefox-{from}-{to}.partial.mar"
    )
}

/// e.g. `https://ftp.mozilla.org/pub/firefox/releases/152.0.6/update/win64/en-US/firefox-152.0.6.complete.mar`
pub fn complete_mar_url(version: &str, platform: &str) -> String {
    format!(
        "https://ftp.mozilla.org/pub/firefox/releases/{version}/update/{platform}/en-US/\
         firefox-{version}.complete.mar"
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

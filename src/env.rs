//! G3: the environment an attempt ran in, written to `<snapshot>/environment.txt`.
//!
//! Defender real-time protection, elevation, the `MozillaMaintenance` service,
//! staging, and the updater binary (path, sha256, version resource, stock or
//! custom). Every probe degrades to "unknown" instead of failing the run.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::manifest::{self, Manifest};

/// Which updater binary an attempt runs, as known before the attempt.
#[derive(Clone)]
pub enum UpdaterSource {
    /// No updater runs (`--swap-test`).
    None,
    /// The stock `updater.exe` of the FROM base (copied into each attempt's tree).
    Stock(PathBuf),
    /// `--custom-updater <path>` (runs as `updater-custom.exe`).
    Custom(PathBuf),
    /// `--custom-updater <path> --custom-updater-inplace` (H1): copied over
    /// `install\updater.exe` and run from there.
    CustomInPlace(PathBuf),
}

pub struct Environment {
    pub when: String,
    pub defender_rtp: String,
    pub defender_mode: String,
    pub elevated: String,
    pub maintenance_service: String,
    pub staging: &'static str,
    pub updater: String,
    pub updater_path: String,
    pub updater_sha256: String,
    pub updater_version: String,
}

impl Environment {
    /// Probe everything now. `from`/`to` identify a stock updater's origin.
    pub fn probe(src: &UpdaterSource, from: &Manifest, to: &Manifest, from_label: &str, to_label: &str) -> Environment {
        let exe = match src {
            UpdaterSource::None => None,
            UpdaterSource::Stock(p) | UpdaterSource::Custom(p) | UpdaterSource::CustomInPlace(p) => Some(p.as_path()),
        };
        let ps = powershell_probe(exe);
        let get = |k: &str| ps.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let unknown = || "unknown".to_string();

        let (updater, updater_path, updater_sha256, updater_version) = match exe {
            None => ("none (no updater runs)".to_string(), "-".to_string(), "-".to_string(), "-".to_string()),
            Some(p) => {
                let hash = manifest::hash_file(p).ok();
                let origin = hash.as_ref().map_or(String::new(), |h| {
                    let hit = |m: &Manifest| m.files.get("updater.exe") == Some(h);
                    if hit(from) {
                        format!(", same bytes as the FROM {from_label} updater.exe")
                    } else if hit(to) {
                        format!(", same bytes as the TO {to_label} updater.exe")
                    } else {
                        ", matches neither FROM nor TO updater.exe".to_string()
                    }
                });
                let kind = match src {
                    UpdaterSource::Custom(_) => format!("custom (--custom-updater, runs as updater-custom.exe{origin})"),
                    UpdaterSource::CustomInPlace(_) => format!(
                        "custom, in place (--custom-updater-inplace, copied over install\\updater.exe{origin}; \
                         the FROM reference's updater.exe is this build)"
                    ),
                    _ => format!("stock (updater.exe of the FROM base{origin})"),
                };
                let version = match (get("FileVersion"), get("ProductVersion")) {
                    (Some(f), Some(p)) => format!("FileVersion {f}, ProductVersion {p}"),
                    (Some(f), None) => format!("FileVersion {f}"),
                    _ => unknown(),
                };
                (
                    kind,
                    p.display().to_string(),
                    hash.map_or_else(unknown, |h| manifest::bytes_to_hex(&h.sha256)),
                    version,
                )
            }
        };

        Environment {
            when: get("When").unwrap_or_else(unknown),
            defender_rtp: get("RealTimeProtectionEnabled").unwrap_or_else(unknown),
            defender_mode: get("AMRunningMode").unwrap_or_else(unknown),
            elevated: match is_elevated() {
                Some(true) => "yes".to_string(),
                Some(false) => "no".to_string(),
                None => unknown(),
            },
            maintenance_service: maintenance_service(),
            staging: if matches!(src, UpdaterSource::None) {
                "n/a (no updater runs)"
            } else {
                "non-staged (in place: working dir = install dir)"
            },
            updater,
            updater_path,
            updater_sha256,
            updater_version,
        }
    }

    /// One line for the start of a run.
    pub fn summary(&self) -> String {
        let updater = if self.updater_path == "-" {
            "no updater".to_string()
        } else {
            let sha = self.updater_sha256.get(..12).unwrap_or(&self.updater_sha256);
            format!(
                "{}, {} updater sha256={sha}.. [{}]",
                self.staging.split(' ').next().unwrap_or(self.staging),
                self.updater.split(' ').next().unwrap_or(&self.updater),
                self.updater_version,
            )
        };
        format!(
            "Environment: Defender RTP={} ({}), elevated={}, MozillaMaintenance={}, {updater}, Glean upload={}, crash ping={}",
            self.defender_rtp, self.defender_mode, self.elevated, self.maintenance_service,
            if crate::updater::glean_upload() { "real" } else { "faked" },
            crate::crash_report::short(),
        )
    }

    pub fn render(&self) -> String {
        format!(
            "probed at:                  {}\n\
             Defender real-time:         RealTimeProtectionEnabled={}\n\
             Defender mode:              AMRunningMode={}\n\
             harness elevated:           {}\n\
             MozillaMaintenance service: {}\n\
             update mode:                {}\n\
             updater:                    {}\n\
             updater path:               {}\n\
             updater sha256:             {}\n\
             updater version resource:   {}\n\
             Glean ping upload:          {}\n\
             crash reporting:            {}\n",
            self.when,
            self.defender_rtp,
            self.defender_mode,
            self.elevated,
            self.maintenance_service,
            self.staging,
            self.updater,
            self.updater_path,
            self.updater_sha256,
            self.updater_version,
            glean_upload_text(),
            crate::crash_report::text(),
        )
    }

    /// Write `environment.txt` into `dir`; a failure is returned as a warning line.
    pub fn write_into(&self, dir: &Path) -> Option<String> {
        let f = dir.join("environment.txt");
        std::fs::write(&f, self.render())
            .err()
            .map(|e| format!("  warning: could not write {}: {e}\n", f.display()))
    }
}

/// One `powershell -NoProfile` call: time, Defender state, version resource.
/// Output is `key=value` lines; a failing piece is simply absent.
fn powershell_probe(exe: Option<&Path>) -> Vec<(String, String)> {
    const SCRIPT: &str = "$ErrorActionPreference='SilentlyContinue'; \
        'When=' + (Get-Date -Format o); \
        try { $s = Get-MpComputerStatus -ErrorAction Stop; \
              'RealTimeProtectionEnabled=' + $s.RealTimeProtectionEnabled; \
              'AMRunningMode=' + $s.AMRunningMode } catch {}; \
        if ($env:G3_UPDATER) { $v = (Get-Item -LiteralPath $env:G3_UPDATER).VersionInfo; \
              if ($v.FileVersion) { 'FileVersion=' + $v.FileVersion }; \
              if ($v.ProductVersion) { 'ProductVersion=' + $v.ProductVersion } }";
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
    crate::crash_report::host_env(&mut cmd);
    match exe {
        Some(p) => cmd.env("G3_UPDATER", p),
        None => cmd.env_remove("G3_UPDATER"),
    };
    let Ok(out) = cmd.output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().split_once('='))
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `sc.exe query MozillaMaintenance`: 0 = installed (with its state), 1060 = not installed.
fn maintenance_service() -> String {
    let Ok(out) = Command::new("sc.exe").args(["query", "MozillaMaintenance"]).output() else {
        return "unknown".to_string();
    };
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let state = text
                .lines()
                .find(|l| l.trim_start().starts_with("STATE"))
                .and_then(|l| l.split_whitespace().last())
                .unwrap_or("?");
            format!("installed ({state})")
        }
        Some(1060) => "not installed".to_string(),
        c => format!("unknown (sc.exe exit {c:?})"),
    }
}

/// Whether this process's token is elevated (`TokenElevation`).
fn is_elevated() -> Option<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        (ok != 0).then_some(elev.TokenIsElevated != 0)
    }
}

/// SR-O21: how harness-launched Firefox uploads Glean pings.
fn glean_upload_text() -> String {
    let line = crate::updater::glean_pref_line();
    if crate::updater::glean_upload() {
        format!("real (--glean-upload; user.js {line})")
    } else {
        format!("faked by FOG, no request (user.js {line})")
    }
}

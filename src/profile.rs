//! Profile version stamps (`compatibility.ini` `LastVersion`) and the downgrade
//! verdict: is the profile stamped by a newer major than the installed firefox.exe?
//! Pure: file reads only, no process launching.

use std::fmt;
use std::path::Path;

use crate::manifest::TreeReport;
use crate::mar::read_ini_value;

/// `LastVersion=<version>_<appBuildID>/<platformBuildID>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub version: String,
    pub app_build_id: String,
    pub platform_build_id: String,
}

impl Stamp {
    /// Parse `<profile_dir>/compatibility.ini` `[Compatibility] LastVersion`.
    /// `None` when the file or key is missing or the value is malformed.
    pub fn read(profile_dir: &Path) -> Option<Stamp> {
        let v = read_ini_value(&profile_dir.join("compatibility.ini"), "Compatibility", "LastVersion")?;
        Stamp::parse(&v)
    }

    fn parse(s: &str) -> Option<Stamp> {
        let (version, rest) = s.split_once('_')?;
        let (app, platform) = rest.split_once('/')?;
        if version.is_empty() {
            return None;
        }
        Some(Stamp {
            version: version.to_string(),
            app_build_id: app.to_string(),
            platform_build_id: platform.to_string(),
        })
    }

    /// The stamp a pristine reference tree's firefox.exe writes, from
    /// `application.ini` `[App] Version`/`BuildID` and `platform.ini` `[Build] BuildID`.
    pub fn expected(tree: &Path) -> Result<Stamp, String> {
        let (version, app_build_id) = crate::mar::app_version(tree)?;
        let pini = tree.join("platform.ini");
        let platform_build_id = read_ini_value(&pini, "Build", "BuildID")
            .ok_or_else(|| format!("{}: missing [Build] BuildID", pini.display()))?;
        Ok(Stamp { version, app_build_id, platform_build_id })
    }
}

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}_{}/{}", self.version, self.app_build_id, self.platform_build_id)
    }
}

/// Major version: the part before the first `.` (as `CompareCompatVersions` does).
/// Unparseable -> 0.
pub fn major(version: &str) -> u32 {
    version.split('.').next().and_then(|m| m.trim().parse().ok()).unwrap_or(0)
}

/// FROM and TO expected stamps, computed once after prepare.
#[derive(Clone)]
pub struct ExpectedStamps {
    pub from: Stamp,
    pub to: Stamp,
}

impl ExpectedStamps {
    pub fn from_trees(from_tree: &Path, to_tree: &Path) -> Result<ExpectedStamps, String> {
        Ok(ExpectedStamps { from: Stamp::expected(from_tree)?, to: Stamp::expected(to_tree)? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampSource {
    AtFrom,
    AtTo,
    Other,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExeSource {
    From,
    To,
    Unknown,
}

impl ExeSource {
    /// `rel` in `updated` -> To, in `stale` or `injected` (`--corrupt-source`,
    /// judged at-FROM) -> From, else Unknown.
    fn of(report: &TreeReport, rel: &str) -> ExeSource {
        let has = |v: &Vec<String>| v.iter().any(|f| f.eq_ignore_ascii_case(rel));
        if has(&report.updated) {
            ExeSource::To
        } else if has(&report.stale) || has(&report.injected) {
            ExeSource::From
        } else {
            ExeSource::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileVerdict {
    Ahead,
    NotAhead,
    NoStamp,
}

impl ProfileVerdict {
    pub fn label(self) -> &'static str {
        match self {
            ProfileVerdict::Ahead => "AHEAD",
            ProfileVerdict::NotAhead => "NOT-AHEAD",
            ProfileVerdict::NoStamp => "NO-STAMP",
        }
    }
}

#[derive(Clone)]
pub struct ProfileReport {
    pub stamp: Option<Stamp>,
    pub source: StampSource,
    pub exe: ExeSource,
    pub xul: ExeSource,
    /// Version of the installed firefox.exe the stamp is judged against.
    /// When `exe` is Unknown (corrupt/missing), FROM is assumed: the lower
    /// major, i.e. the version that would show the downgrade dialog.
    pub installed_version: String,
    pub verdict: ProfileVerdict,
    pub expected: ExpectedStamps,
}

impl ProfileReport {
    pub fn build(profile_dir: &Path, tree: &TreeReport, expected: &ExpectedStamps) -> ProfileReport {
        let stamp = Stamp::read(profile_dir);
        let source = match &stamp {
            None => StampSource::None,
            Some(s) if *s == expected.from => StampSource::AtFrom,
            Some(s) if *s == expected.to => StampSource::AtTo,
            Some(_) => StampSource::Other,
        };
        let exe = ExeSource::of(tree, "firefox.exe");
        let xul = ExeSource::of(tree, "xul.dll");
        let installed_version = match exe {
            ExeSource::To => expected.to.version.clone(),
            ExeSource::From | ExeSource::Unknown => expected.from.version.clone(),
        };
        let verdict = match &stamp {
            None => ProfileVerdict::NoStamp,
            Some(s) if major(&s.version) > major(&installed_version) => ProfileVerdict::Ahead,
            Some(_) => ProfileVerdict::NotAhead,
        };
        ProfileReport { stamp, source, exe, xul, installed_version, verdict, expected: expected.clone() }
    }

    /// `--chain-mar` step 2: the installed firefox.exe matches neither step-2
    /// reference but an older tree (step 1's FROM): judge the stamp against
    /// that `version` instead.
    pub fn override_installed(&mut self, version: &str) {
        self.installed_version = version.to_string();
        self.verdict = match &self.stamp {
            None => ProfileVerdict::NoStamp,
            Some(s) if major(&s.version) > major(version) => ProfileVerdict::Ahead,
            Some(_) => ProfileVerdict::NotAhead,
        };
    }

    pub fn render(&self) -> String {
        let stamp = self.stamp.as_ref().map_or("(none)".to_string(), |s| s.to_string());
        let unknown = if self.exe == ExeSource::Unknown { " (exe unknown, assuming FROM)" } else { "" };
        format!(
            "profile: stamp={stamp} ({:?}) exe={:?} xul={:?} -> {}\n  \
             installed firefox.exe version: {}{unknown}\n  \
             expected FROM stamp: {}\n  \
             expected TO stamp:   {}\n",
            self.source,
            self.exe,
            self.xul,
            self.verdict.label(),
            self.installed_version,
            self.expected.from,
            self.expected.to,
        )
    }
}

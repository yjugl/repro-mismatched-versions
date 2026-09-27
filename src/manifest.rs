//! Content fingerprints of a reference install tree, and a classifier that judges
//! a post-update tree against two references (the from and to versions).
//! Classification is by content (size + sha256), not by the updater's `update.status`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

fn is_ignored(rel: &str) -> bool {
    let rel = rel.replace('/', "\\");
    rel.ends_with(".moz-backup")
        || rel.ends_with(".moz-draft")
        || rel.starts_with("tobedeleted\\")
        || rel.starts_with("updating\\")
        || rel == "update-settings.ini"
        || rel == "WILLFAIL"
}

/// Size + SHA-256 of one file.
#[derive(Clone, PartialEq, Eq)]
pub struct FileHash {
    pub size: u64,
    pub sha256: [u8; 32],
}

/// Content fingerprint of a whole install tree: `rel path (\\-separated) -> hash`.
pub struct Manifest {
    pub files: BTreeMap<String, FileHash>,
}

impl Manifest {
    /// Build a manifest by hashing every non-ignored file under `root`.
    pub fn build(root: &Path) -> Result<Manifest, String> {
        let mut files = BTreeMap::new();
        let mut rels = Vec::new();
        walk(root, root, &mut rels)?;
        for rel in rels {
            if is_ignored(&rel) {
                continue;
            }
            let path = root.join(rel.replace('\\', "/"));
            files.insert(rel, hash_file(&path)?);
        }
        Ok(Manifest { files })
    }

    /// Load a cached manifest from `cache` if present and parseable, else build it
    /// from `root` and write the cache. Rebuild is triggered by deleting `cache`
    /// (which lives beside the tree it describes, so wiping the base wipes it too).
    pub fn load_or_build(root: &Path, cache: &Path) -> Result<Manifest, String> {
        if let Ok(m) = Manifest::load(cache) {
            println!("  cached manifest: {} ({} files)", cache.display(), m.files.len());
            return Ok(m);
        }
        println!("  fingerprinting {} ...", root.display());
        let m = Manifest::build(root)?;
        if let Err(e) = m.save(cache) {
            eprintln!("  warning: could not cache manifest {}: {e}", cache.display());
        }
        println!("  fingerprinted {} files", m.files.len());
        Ok(m)
    }

    fn load(cache: &Path) -> Result<Manifest, String> {
        let f = File::open(cache).map_err(|e| format!("open {}: {e}", cache.display()))?;
        let mut files = BTreeMap::new();
        for line in BufReader::new(f).lines() {
            let line = line.map_err(|e| format!("read {}: {e}", cache.display()))?;
            if line.is_empty() {
                continue;
            }
            // format: <hex-sha256>\t<size>\t<rel-path>
            let mut it = line.splitn(3, '\t');
            let hex = it.next().ok_or("bad manifest line")?;
            let size = it.next().ok_or("bad manifest line")?;
            let rel = it.next().ok_or("bad manifest line")?;
            let sha256 = hex_to_bytes(hex).ok_or("bad manifest hash")?;
            let size = size.parse::<u64>().map_err(|_| "bad manifest size")?;
            files.insert(rel.to_string(), FileHash { size, sha256 });
        }
        if files.is_empty() {
            return Err("empty manifest".to_string());
        }
        Ok(Manifest { files })
    }

    fn save(&self, cache: &Path) -> Result<(), String> {
        if let Some(parent) = cache.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let mut out = File::create(cache).map_err(|e| format!("create {}: {e}", cache.display()))?;
        for (rel, h) in &self.files {
            writeln!(out, "{}\t{}\t{}", bytes_to_hex(&h.sha256), h.size, rel)
                .map_err(|e| format!("write {}: {e}", cache.display()))?;
        }
        Ok(())
    }

    /// Classify `tree` against `self` (FROM) and `to`.
    ///
    /// When `verify_unchanged` is false, identical-in-both files are size-checked
    /// only; when true, sha256 is re-verified on disk.
    pub fn classify(
        &self,
        to: &Manifest,
        tree: &Path,
        verify_unchanged: bool,
        ignore: &[&str],
    ) -> Result<TreeReport, String> {
        let mut r = TreeReport::default();

        let mut keys: BTreeSet<&String> = BTreeSet::new();
        keys.extend(self.files.keys());
        keys.extend(to.files.keys());

        for rel in keys {
            if ignore.iter().any(|i| rel.eq_ignore_ascii_case(i)) {
                continue;
            }
            let f = self.files.get(rel);
            let t = to.files.get(rel);
            let path = tree.join(rel.replace('\\', "/"));
            let actual_size = fs::metadata(&path).ok().map(|m| m.len());

            if f == t {
                let expect = t.expect("f == t and one is Some for a union key");
                match actual_size {
                    None => r.destroyed.push(rel.clone()),
                    Some(sz) if sz != expect.size => r.corrupt.push(rel.clone()),
                    Some(_) => {
                        if verify_unchanged && hash_file(&path)?.sha256 != expect.sha256 {
                            r.corrupt.push(rel.clone());
                        } else {
                            r.unchanged.push(rel.clone());
                        }
                    }
                }
                continue;
            }

            match self.discriminate(f, t, &path, actual_size)? {
                Verdict::To => r.updated.push(rel.clone()),
                Verdict::From => r.stale.push(rel.clone()),
                Verdict::Corrupt => r.corrupt.push(rel.clone()),
                Verdict::Missing => r.destroyed.push(rel.clone()),
            }
        }
        // O12: residue, listed apart (a missing tree gives none).
        let mut rels = Vec::new();
        if tree.is_dir() {
            walk(tree, tree, &mut rels)?;
        }
        rels.sort();
        for rel in rels {
            if rel.ends_with(".moz-backup") {
                r.backups.push(rel);
            } else if rel.ends_with(".moz-draft") {
                r.drafts.push(rel);
            }
        }
        Ok(r)
    }

    fn discriminate(
        &self,
        f: Option<&FileHash>,
        t: Option<&FileHash>,
        path: &Path,
        actual_size: Option<u64>,
    ) -> Result<Verdict, String> {
        Ok(match (t, f) {
            (Some(t), Some(f)) => match actual_size {
                None => Verdict::Missing,
                Some(sz) => {
                    if sz == t.size && hash_file(path)?.sha256 == t.sha256 {
                        Verdict::To
                    } else if sz == f.size && hash_file(path)?.sha256 == f.sha256 {
                        Verdict::From
                    } else {
                        Verdict::Corrupt
                    }
                }
            },
            (Some(t), None) => match actual_size {
                None => Verdict::From,
                Some(sz) if sz == t.size && hash_file(path)?.sha256 == t.sha256 => Verdict::To,
                Some(_) => Verdict::Corrupt,
            },
            (None, Some(f)) => match actual_size {
                None => Verdict::To,
                Some(sz) if sz == f.size && hash_file(path)?.sha256 == f.sha256 => Verdict::From,
                Some(_) => Verdict::Corrupt,
            },
            (None, None) => unreachable!("union key belongs to at least one manifest"),
        })
    }
}

enum Verdict {
    To,
    From,
    Corrupt,
    Missing,
}

/// Per-file classification of a tree against the FROM/TO references.
#[derive(Default, Clone)]
pub struct TreeReport {
    pub updated: Vec<String>,
    pub stale: Vec<String>,
    pub corrupt: Vec<String>,
    pub unchanged: Vec<String>,
    pub destroyed: Vec<String>,
    /// `--corrupt-source`: files still holding the harness's own injected
    /// content (FROM with one byte flipped). Reported apart, judged at-FROM.
    pub injected: Vec<String>,
    /// O12: `*.moz-backup` residue in the tree (not judged, only listed).
    pub backups: Vec<String>,
    /// O12: `*.moz-draft` residue in the tree (not judged, only listed; a
    /// leftover draft does not change the state, e.g. `ROLLBACK` stays).
    pub drafts: Vec<String>,
}

impl TreeReport {
    /// Move each `corrupt` file whose content on disk (under `tree`) is its
    /// injected hash to `injected`. `injected` keys are manifest keys
    /// (`\`-separated). Returns whether anything moved.
    pub fn mark_injected(&mut self, tree: &Path, injected: &[(String, FileHash)]) -> Result<bool, String> {
        let mut moved = false;
        for (key, want) in injected {
            let Some(i) = self.corrupt.iter().position(|f| f.eq_ignore_ascii_case(key)) else {
                continue;
            };
            if hash_file(&tree.join(key.replace('\\', "/")))? == *want {
                self.injected.push(self.corrupt.remove(i));
                moved = true;
            }
        }
        Ok(moved)
    }

    pub fn is_clean_updated(&self) -> bool {
        self.stale.is_empty() && self.injected.is_empty() && self.corrupt.is_empty() && self.destroyed.is_empty()
    }

    pub fn is_clean_rolledback(&self) -> bool {
        self.updated.is_empty() && self.corrupt.is_empty() && self.destroyed.is_empty()
    }

    pub fn is_damaged(&self) -> bool {
        !self.is_clean_updated() && !self.is_clean_rolledback()
    }

    /// Write a per-file status summary to `path`.
    pub fn write_summary(
        &self,
        path: &Path,
        from_label: &str,
        to_label: &str,
    ) -> Result<(), String> {
        fn section(out: &mut String, title: &str, note: &str, files: &[String]) {
            out.push_str(&format!("== {title} ({}) ==\n", files.len()));
            if !note.is_empty() {
                out.push_str(note);
                out.push('\n');
            }
            for f in files {
                out.push_str("  ");
                out.push_str(f);
                out.push('\n');
            }
            out.push('\n');
        }

        let mut out = String::new();
        out.push_str(&format!(
            "Per-file status of the install tree, classified by sha256 against the two\n\
             reference versions.  FROM = {from_label}    TARGET = {to_label}\n\n"
        ));

        section(
            &mut out,
            "MATCHES NEITHER VERSION",
            "UNEXPECTED — investigate these first. The bytes on disk are neither the\n\
             FROM nor the TARGET file (truncated / half-written / otherwise corrupt).",
            &self.corrupt,
        );
        section(
            &mut out,
            &format!("AT FROM VERSION ({from_label})"),
            "sha256 matches the FROM release: not updated (stale).",
            &self.stale,
        );
        if !self.injected.is_empty() {
            section(
                &mut out,
                "INJECTED (--corrupt-source)",
                "The harness's own injected content: the FROM file with one byte flipped\n\
                 before the updater started, left as it was. Judged at-FROM for the tree state.",
                &self.injected,
            );
        }
        section(
            &mut out,
            &format!("AT TARGET VERSION ({to_label})"),
            "sha256 matches the TARGET release: correctly updated.",
            &self.updated,
        );
        section(
            &mut out,
            "IDENTICAL IN BOTH VERSIONS",
            "FROM and TARGET ship byte-identical copies of these files, so the update\n\
             is not supposed to change them. sha256 re-checked on disk and matches.",
            &self.unchanged,
        );
        section(
            &mut out,
            "MISSING",
            "Should exist but is gone from the tree.",
            &self.destroyed,
        );
        if !self.backups.is_empty() || !self.drafts.is_empty() {
            // J1: a name with a space (MX's alias slot) is quoted.
            let q = |v: &[String]| -> Vec<String> {
                v.iter().map(|f| if f.contains(' ') { format!("{f:?} (alias slot)") } else { f.clone() }).collect()
            };
            section(
                &mut out,
                "RESIDUE: .moz-backup",
                "Updater backups left in the tree (not judged; the state ignores them).",
                &q(&self.backups),
            );
            section(
                &mut out,
                "RESIDUE: .moz-draft",
                "Updater drafts left in the tree (not judged; the state ignores them).",
                &q(&self.drafts),
            );
        }

        fs::write(path, out).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

// --- helpers --------------------------------------------------------------

/// Size + SHA-256 of an in-memory buffer (`--stale-backup` planted content).
pub fn hash_bytes(bytes: &[u8]) -> FileHash {
    FileHash { size: bytes.len() as u64, sha256: Sha256::digest(bytes).into() }
}

pub fn hash_file(path: &Path) -> Result<FileHash, String> {
    let mut f = BufReader::new(File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut size = 0u64;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let sha256 = hasher.finalize().into();
    Ok(FileHash { size, sha256 })
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read entry: {e}"))?;
        let path = entry.path();
        let ty = entry.file_type().map_err(|e| format!("file_type: {e}"))?;
        if ty.is_dir() {
            walk(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("strip prefix: {e}"))?
                .to_string_lossy()
                .replace('/', "\\");
            out.push(rel);
        }
    }
    Ok(())
}

pub fn bytes_to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

fn hex_to_bytes(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

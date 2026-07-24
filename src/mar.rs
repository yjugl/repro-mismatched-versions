//! MAR reader. On-disk layout (big-endian):
//!
//! ```text
//!   "MAR1"                     (4 bytes)
//!   offset_to_index : u32
//!   file_size       : u64
//!   ... signatures + additional sections + xz-compressed file blobs ...
//!   @offset_to_index:
//!     index_size    : u32
//!     entries until index_size consumed:
//!       offset_to_content : u32
//!       content_size      : u32
//!       flags             : u32   (unix perms; ignored on Windows)
//!       name              : NUL-terminated UTF-8
//! ```
//!
//! Each file blob is an independent `.xz` stream.

use std::fs::{self, File};
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

/// Skipped on extraction: internal to the updater, not part of the install tree.
const SKIP: [&str; 1] = ["updatev3.manifest"];

/// The complete MAR does not carry `update-settings.ini`, but the updater requires it.
const UPDATE_SETTINGS_INI: &str = "\
; If you modify this file updates may fail.\n\
; Do not modify this file.\n\
\n\
[Settings]\n\
ACCEPTED_MAR_CHANNEL_IDS=firefox-mozilla-release\n";

struct Entry {
    offset: u64,
    size: usize,
    name: String,
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Extract `mar_path` into `dest` and write `update-settings.ini`. Cached if `dest` looks complete.
pub fn build_signed_base(mar_path: &Path, dest: &Path) -> Result<(), String> {
    if dest.join("xul.dll.sig").exists() && dest.join("firefox.exe").exists() {
        println!("  cached signed base: {}", dest.display());
        return Ok(());
    }
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("clean {}: {e}", dest.display()))?;
    }
    fs::create_dir_all(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;

    let count = extract(mar_path, dest)?;
    println!("  extracted {count} files from {}", mar_path.display());

    fs::write(dest.join("update-settings.ini"), UPDATE_SETTINGS_INI)
        .map_err(|e| format!("write update-settings.ini: {e}"))?;

    if !dest.join("xul.dll.sig").exists() {
        return Err(format!(
            "extracted MAR but xul.dll.sig missing under {} (unexpected format?)",
            dest.display()
        ));
    }
    Ok(())
}

/// Extract every file entry of a MAR into `dest`, returning the count written.
pub fn extract(mar_path: &Path, dest: &Path) -> Result<usize, String> {
    let mut f = File::open(mar_path).map_err(|e| format!("open {}: {e}", mar_path.display()))?;

    let mut header = [0u8; 8];
    f.read_exact(&mut header).map_err(|e| format!("read MAR header: {e}"))?;
    if &header[..4] != b"MAR1" {
        return Err("not a MAR file (bad magic)".to_string());
    }
    let offset_to_index = be_u32(&header[4..8]) as u64;

    let entries = read_index(&mut f, offset_to_index)?;

    let mut written = 0;
    for e in &entries {
        if SKIP.contains(&e.name.as_str()) {
            continue;
        }
        f.seek(SeekFrom::Start(e.offset))
            .map_err(|e2| format!("seek to {}: {e2}", e.offset))?;
        let mut blob = vec![0u8; e.size];
        f.read_exact(&mut blob)
            .map_err(|e2| format!("read blob for {}: {e2}", e.name))?;

        let out_path = dest.join(rel_to_native(&e.name));
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e2| format!("create {}: {e2}", parent.display()))?;
        }
        let out = File::create(&out_path).map_err(|e2| format!("create {}: {e2}", out_path.display()))?;
        let mut writer = BufWriter::new(out);
        let mut decoder = xz2::read::XzDecoder::new(Cursor::new(&blob));
        io::copy(&mut decoder, &mut writer)
            .map_err(|e2| format!("xz-decompress {}: {e2}", e.name))?;
        written += 1;
    }
    Ok(written)
}

fn read_index(f: &mut File, offset_to_index: u64) -> Result<Vec<Entry>, String> {
    f.seek(SeekFrom::Start(offset_to_index))
        .map_err(|e| format!("seek to index: {e}"))?;
    let mut size_buf = [0u8; 4];
    f.read_exact(&mut size_buf).map_err(|e| format!("read index size: {e}"))?;
    let index_size = be_u32(&size_buf) as usize;

    let mut idx = vec![0u8; index_size];
    f.read_exact(&mut idx).map_err(|e| format!("read index: {e}"))?;

    let mut entries = Vec::new();
    let mut p = 0usize;
    while p + 12 <= idx.len() {
        let offset = be_u32(&idx[p..p + 4]) as u64;
        let size = be_u32(&idx[p + 4..p + 8]) as usize;
        // idx[p+8..p+12] = flags (unix perms); unused on Windows.
        p += 12;
        let start = p;
        while p < idx.len() && idx[p] != 0 {
            p += 1;
        }
        if p >= idx.len() {
            return Err("malformed MAR index (unterminated name)".to_string());
        }
        let name = String::from_utf8_lossy(&idx[start..p]).into_owned();
        p += 1; // skip NUL
        entries.push(Entry { offset, size, name });
    }
    Ok(entries)
}

/// MAR names use '/'; turn into a relative native path, guarding against absolute
/// or `..` components.
fn rel_to_native(name: &str) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for comp in name.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            continue;
        }
        out.push(comp);
    }
    out
}

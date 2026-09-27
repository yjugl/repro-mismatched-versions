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
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Skipped on extraction: internal to the updater, not part of the install tree.
const SKIP: [&str; 1] = ["updatev3.manifest"];

/// The complete MAR does not carry `update-settings.ini`, but the updater requires it.
fn update_settings_ini(channel_id: &str) -> String {
    format!(
        "; If you modify this file updates may fail.\n\
         ; Do not modify this file.\n\
         \n\
         [Settings]\n\
         ACCEPTED_MAR_CHANNEL_IDS={channel_id}\n"
    )
}

struct Entry {
    offset: u64,
    size: usize,
    flags: u32,
    name: String,
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Extract `mar_path` into `dest` and write `update-settings.ini`. Cached if `dest` looks complete.
pub fn build_signed_base(mar_path: &Path, dest: &Path, channel_id: &str) -> Result<(), String> {
    if dest.join("xul.dll.sig").exists() && dest.join("firefox.exe").exists() {
        println!("  cached signed base: {}", dest.display());
        // update-settings.ini is only written on extraction; fix it up if a cached
        // base was built with a different channel ID.
        let settings = dest.join("update-settings.ini");
        let want = update_settings_ini(channel_id);
        if fs::read_to_string(&settings).ok().as_deref() != Some(want.as_str()) {
            fs::write(&settings, want).map_err(|e| format!("write update-settings.ini: {e}"))?;
            println!("  rewrote update-settings.ini (ACCEPTED_MAR_CHANNEL_IDS={channel_id})");
        }
        return Ok(());
    }
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("clean {}: {e}", dest.display()))?;
    }
    fs::create_dir_all(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;

    let count = extract(mar_path, dest)?;
    println!("  extracted {count} files from {}", mar_path.display());

    fs::write(dest.join("update-settings.ini"), update_settings_ini(channel_id))
        .map_err(|e| format!("write update-settings.ini: {e}"))?;

    if !dest.join("xul.dll.sig").exists() {
        return Err(format!(
            "extracted MAR but xul.dll.sig missing under {} (unexpected format?)",
            dest.display()
        ));
    }
    Ok(())
}

/// Read `key` from `[section]` of an ini file. Tolerates CRLF, a BOM and surrounding whitespace.
pub fn read_ini_value(path: &Path, section: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_section = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_section = line[1..line.len() - 1].trim().eq_ignore_ascii_case(section);
        } else if in_section {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

/// `[App] Version` and `BuildID` from `<tree>/application.ini`.
pub fn app_version(tree: &Path) -> Result<(String, String), String> {
    let ini = tree.join("application.ini");
    let get = |key| {
        read_ini_value(&ini, "App", key)
            .ok_or_else(|| format!("{}: missing [App] {key}", ini.display()))
    };
    Ok((get("Version")?, get("BuildID")?))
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

fn read_index(f: &mut (impl Read + Seek), offset_to_index: u64) -> Result<Vec<Entry>, String> {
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
        let flags = be_u32(&idx[p + 8..p + 12]);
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
        entries.push(Entry { offset, size, flags, name });
    }
    Ok(entries)
}

/// Decompressed size of each named entry of a MAR (`--fill-to`, I1: the
/// `updating/<N>.patch` files a partial writes in PREPARE). Names not in the
/// MAR are left out.
pub fn entry_sizes(mar_path: &Path, names: &[&str]) -> Result<std::collections::BTreeMap<String, u64>, String> {
    let mut f = File::open(mar_path).map_err(|e| format!("open {}: {e}", mar_path.display()))?;
    let mut header = [0u8; 8];
    f.read_exact(&mut header).map_err(|e| format!("read header: {e}"))?;
    if &header[..4] != b"MAR1" {
        return Err("not a MAR file (bad magic)".to_string());
    }
    let entries = read_index(&mut f, be_u32(&header[4..8]) as u64)?;
    let mut out = std::collections::BTreeMap::new();
    for e in entries.iter().filter(|e| names.contains(&e.name.as_str())) {
        f.seek(SeekFrom::Start(e.offset)).map_err(|e2| format!("seek to {}: {e2}", e.offset))?;
        let mut blob = vec![0u8; e.size];
        f.read_exact(&mut blob).map_err(|e2| format!("read blob for {}: {e2}", e.name))?;
        let mut decoder = xz2::read::XzDecoder::new(Cursor::new(&blob));
        let n = io::copy(&mut decoder, &mut io::sink()).map_err(|e2| format!("xz-decompress {}: {e2}", e.name))?;
        out.insert(e.name.clone(), n);
    }
    Ok(out)
}

/// Read and decompress `updatev3.manifest` from a MAR file.
pub fn read_manifest(mar_path: &Path) -> Result<String, String> {
    let mut f = File::open(mar_path).map_err(|e| format!("open {}: {e}", mar_path.display()))?;

    let mut header = [0u8; 8];
    f.read_exact(&mut header).map_err(|e| format!("read header: {e}"))?;
    if &header[..4] != b"MAR1" {
        return Err("not a MAR file (bad magic)".to_string());
    }
    let offset_to_index = be_u32(&header[4..8]) as u64;
    let entries = read_index(&mut f, offset_to_index)?;

    let entry = entries
        .iter()
        .find(|e| e.name == "updatev3.manifest")
        .ok_or("updatev3.manifest not found in MAR")?;

    f.seek(SeekFrom::Start(entry.offset))
        .map_err(|e| format!("seek: {e}"))?;
    let mut blob = vec![0u8; entry.size];
    f.read_exact(&mut blob)
        .map_err(|e| format!("read manifest blob: {e}"))?;

    let mut text = Vec::new();
    let mut decoder = xz2::read::XzDecoder::new(Cursor::new(&blob));
    decoder
        .read_to_end(&mut text)
        .map_err(|e| format!("decompress manifest: {e}"))?;

    String::from_utf8(text).map_err(|e| format!("manifest not UTF-8: {e}"))
}

/// Names of every entry of a MAR, in index order (J1: whether a MAR already
/// carries an entry that MX's `add` lines need).
pub fn entry_names(mar_path: &Path) -> Result<Vec<String>, String> {
    let mut f = File::open(mar_path).map_err(|e| format!("open {}: {e}", mar_path.display()))?;
    let mut header = [0u8; 8];
    f.read_exact(&mut header).map_err(|e| format!("read header: {e}"))?;
    if &header[..4] != b"MAR1" {
        return Err("not a MAR file (bad magic)".to_string());
    }
    Ok(read_index(&mut f, be_u32(&header[4..8]) as u64)?.into_iter().map(|e| e.name).collect())
}

/// Rewrite a MAR, replacing its `updatev3.manifest` with `new_manifest_text`.
/// Everything else (signatures, blobs) is copied verbatim — the signatures will
/// be invalid, so this is meant for use with a custom (signature-ignoring) updater.
/// `extra_entries` are appended (each its own xz blob, so two names never
/// share a content offset: `mar_find_item` refuses a second lookup of one);
/// `replace_entries` (J1, MXCK's `precomplete`) replace the content of
/// existing entries of that name.
pub fn rewrite_mar_manifest(
    original: &Path,
    output: &Path,
    new_manifest_text: &str,
    extra_entries: &[(&str, &[u8])],
    replace_entries: &[(&str, &[u8])],
) -> Result<(), String> {
    let data = fs::read(original).map_err(|e| format!("read {}: {e}", original.display()))?;
    if data.len() < 16 || &data[..4] != b"MAR1" {
        return Err("not a MAR file".to_string());
    }
    let offset_to_index = be_u32(&data[4..8]) as u64;

    let mut cursor = Cursor::new(data.as_slice());
    let entries = read_index(&mut cursor, offset_to_index)?;

    let blob_start = entries
        .iter()
        .map(|e| e.offset)
        .min()
        .ok_or("no entries in MAR")?;

    let new_manifest_blob = xz_compress(new_manifest_text.as_bytes())?;
    for (name, _) in replace_entries {
        if !entries.iter().any(|e| e.name == *name) {
            return Err(format!("rewrite MAR: no entry `{name}` to replace in {}", original.display()));
        }
    }
    for (name, _) in extra_entries {
        if entries.iter().any(|e| e.name == *name) {
            return Err(format!("rewrite MAR: `{name}` is already an entry of {}", original.display()));
        }
    }

    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..blob_start as usize]);

    let mut new_info: Vec<(u64, usize)> = vec![(0, 0); entries.len()];

    let mut sorted: Vec<(usize, &Entry)> = entries.iter().enumerate().collect();
    sorted.sort_by_key(|(_, e)| e.offset);

    for &(idx, entry) in &sorted {
        let new_offset = out.len() as u64;
        if entry.name == "updatev3.manifest" {
            new_info[idx] = (new_offset, new_manifest_blob.len());
            out.extend_from_slice(&new_manifest_blob);
        } else if let Some((_, content)) = replace_entries.iter().find(|(n, _)| *n == entry.name) {
            let blob = xz_compress(content)?;
            new_info[idx] = (new_offset, blob.len());
            out.extend_from_slice(&blob);
        } else {
            new_info[idx] = (new_offset, entry.size);
            out.extend_from_slice(&data[entry.offset as usize..entry.offset as usize + entry.size]);
        }
    }

    let mut extra_info: Vec<(u64, usize)> = Vec::new();
    for &(_, content) in extra_entries {
        let blob = xz_compress(content)?;
        let offset = out.len() as u64;
        extra_info.push((offset, blob.len()));
        out.extend_from_slice(&blob);
    }

    let new_index_offset = out.len() as u32;

    let mut index_bytes = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let (off, sz) = new_info[i];
        index_bytes.extend_from_slice(&(off as u32).to_be_bytes());
        index_bytes.extend_from_slice(&(sz as u32).to_be_bytes());
        index_bytes.extend_from_slice(&entry.flags.to_be_bytes());
        index_bytes.extend_from_slice(entry.name.as_bytes());
        index_bytes.push(0);
    }
    for (i, &(name, _)) in extra_entries.iter().enumerate() {
        let (off, sz) = extra_info[i];
        index_bytes.extend_from_slice(&(off as u32).to_be_bytes());
        index_bytes.extend_from_slice(&(sz as u32).to_be_bytes());
        index_bytes.extend_from_slice(&0o644u32.to_be_bytes());
        index_bytes.extend_from_slice(name.as_bytes());
        index_bytes.push(0);
    }
    let index_size = index_bytes.len() as u32;
    out.extend_from_slice(&index_size.to_be_bytes());
    out.extend_from_slice(&index_bytes);

    let total_size = out.len() as u64;
    out[4..8].copy_from_slice(&new_index_offset.to_be_bytes());
    out[8..16].copy_from_slice(&total_size.to_be_bytes());

    fs::write(output, &out).map_err(|e| format!("write {}: {e}", output.display()))
}

fn xz_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = xz2::write::XzEncoder::new(Vec::new(), 6);
    encoder
        .write_all(data)
        .map_err(|e| format!("xz compress: {e}"))?;
    encoder.finish().map_err(|e| format!("xz finish: {e}"))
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

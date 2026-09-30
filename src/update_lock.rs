//! SR-O6: no harness-launched Firefox can check for, download, stage or
//! apply an application update.
//!
//! Firefox's update service (`UpdateService.sys.mjs`, 140 to 157 alike)
//! does nothing without the per-installation **update mutex**
//! (`nsIUpdateMutex`, `toolkit/xre/nsUpdateMutex.cpp`): an `nsProfileLock`
//! on the installation's update root, i.e. `parent.lock` opened with no
//! sharing in `%ProgramData%\Mozilla-1de4eec8-1241-4177-a864-e594e8d1fb38\
//! updates\<install hash>\`. Without it `#asyncInit` returns early (no
//! post-update processing, no resumed download), `canCheckForUpdates` is
//! false (the background timer's check and `CheckerService.checkForUpdates`
//! give up before any request) and `getCanStageUpdates` refuses staging.
//! This is the state of a second Firefox of the same installation, so it
//! changes nothing else in the browser (profile, session store, prefs).
//!
//! `hold(install)` takes that lock for `install`'s update root before a
//! harness launch (or a whole sweep attempt: stray, callback, relaunches) and
//! keeps it until the returned guard is dropped. It touches neither the
//! install tree (the updater under test reads `distribution/policies.json`
//! from 152 on, which rules out the `DisableAppUpdate` policy there) nor the
//! profile (`user.js` prefs cannot turn the check off in a release build:
//! `app.update.disabledForTesting` needs automation, the URL comes from
//! `application.ini`, and on Windows `app.update.auto` lives per install).
//! The harness's own `updater.exe` never takes this lock (its lock is
//! `<install>\firefox.exe.update_in_progress.lock` and friends).
//!
//! The install hash is the one Firefox uses (`GetCommonUpdateDirectory` in
//! `commonupdatedir.cpp`): the `TaskBarIDs` value cached in the registry
//! (HKLM, then HKCU `SOFTWARE\Mozilla\Firefox\TaskBarIDs`, value = install
//! path), else `CityHash64` (v1.1, `other-licenses/nsis/Contrib/CityHash`) of
//! the install path's UTF-16LE bytes, in upper-case hex without padding.
//! Both the path as given and its canonical form are locked when they
//! differ. A pending update found in a locked update root (`updates\0\` with
//! an `update.status`, left by an earlier run) is deleted, since Firefox's
//! startup (`ProcessUpdates`) would apply it without the mutex. An update
//! root the guard created is removed again when the last guard for it goes.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `ROOT_UPDATE_DIR_NAME` of `commonupdatedir.cpp`.
const ROOT_UPDATE_DIR_NAME: &str = "Mozilla-1de4eec8-1241-4177-a864-e594e8d1fb38";

struct Held {
    count: usize,
    handle: isize,
    created: bool,
}

static HELD: Mutex<Option<HashMap<PathBuf, Held>>> = Mutex::new(None);

/// Holds the update mutex of an installation until dropped.
pub struct UpdateLock {
    roots: Vec<PathBuf>,
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let mut guard = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = guard.as_mut() else { return };
        for root in &self.roots {
            let last = match map.get_mut(root) {
                Some(h) => {
                    h.count -= 1;
                    h.count == 0
                }
                None => false,
            };
            if last {
                if let Some(h) = map.remove(root) {
                    unsafe {
                        windows_sys::Win32::Foundation::CloseHandle(h.handle as _);
                    }
                    if h.created {
                        let _ = fs::remove_dir_all(root);
                    }
                }
            }
        }
    }
}

/// Take the update mutex of `install` (see the module doc). Never fails: a
/// root that cannot be locked is reported on stderr and skipped.
pub fn hold(install: &Path) -> UpdateLock {
    let mut roots = Vec::new();
    let mut guard = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    for root in update_roots(install) {
        if let Some(h) = map.get_mut(&root) {
            h.count += 1;
            roots.push(root);
            continue;
        }
        match lock_root(&root) {
            Ok((handle, created)) => {
                map.insert(root.clone(), Held { count: 1, handle, created });
                roots.push(root);
            }
            Err(e) => eprintln!("  WARNING (SR-O6): update mutex for {} not taken: {e}", install.display()),
        }
    }
    UpdateLock { roots }
}

/// The update roots Firefox may use for `install` (as given and canonical).
pub fn update_roots(install: &Path) -> Vec<PathBuf> {
    let base = match std::env::var_os("ProgramData") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(r"C:\ProgramData"),
    };
    let mut paths = Vec::new();
    if let Ok(abs) = std::path::absolute(install) {
        paths.push(abs.to_string_lossy().into_owned());
    }
    if let Ok(canon) = fs::canonicalize(install) {
        let s = canon.to_string_lossy().into_owned();
        let s = s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s);
        paths.push(s);
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    for p in paths {
        let p = p.trim_end_matches('\\').to_string();
        let root = base.join(ROOT_UPDATE_DIR_NAME).join("updates").join(install_hash(&p));
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Firefox's install hash of `path` (registry cache first, as Firefox does).
pub fn install_hash(path: &str) -> String {
    if let Some(h) = cached_hash(path) {
        return h;
    }
    let bytes: Vec<u8> = path.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    format!("{:X}", city_hash64(&bytes))
}

fn cached_hash(path: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let key: Vec<u16> = r"SOFTWARE\Mozilla\Firefox\TaskBarIDs".encode_utf16().chain([0]).collect();
    let value: Vec<u16> = path.encode_utf16().chain([0]).collect();
    for hive in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let mut buf = [0u16; 64];
        let mut size = (buf.len() * 2) as u32;
        let rv = unsafe {
            RegGetValueW(hive, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
        };
        if rv == 0 {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let s = String::from_utf16_lossy(&buf[..n]);
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// Create `root` if needed, delete a pending update in it, and open
/// `root\parent.lock` with no sharing (as `nsProfileLock` does).
fn lock_root(root: &Path) -> Result<(isize, bool), String> {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_ALWAYS};

    let created = !root.is_dir();
    if created {
        fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    }
    let pending = root.join("updates").join("0");
    if pending.join("update.status").exists() {
        let status = fs::read_to_string(pending.join("update.status")).unwrap_or_default();
        eprintln!(
            "  WARNING (SR-O6): pending update in {} (status {:?}) deleted, Firefox would apply it at startup",
            pending.display(),
            status.trim()
        );
        let _ = fs::remove_dir_all(root.join("updates"));
        for f in ["active-update.xml", "updates.xml"] {
            let _ = fs::remove_file(root.join(f));
        }
    }
    let lock: Vec<u16> = root.join("parent.lock").as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
    let h = unsafe {
        CreateFileW(lock.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        if created {
            let _ = fs::remove_dir_all(root);
        }
        return Err(format!("open {}: {err}", root.join("parent.lock").display()));
    }
    Ok((h as isize, created))
}

// --- CityHash64 v1.1 (Mozilla's other-licenses/nsis/Contrib/CityHash) ---

const K0: u64 = 0xc3a5c85c97cb3127;
const K1: u64 = 0xb492b66fbe98f273;
const K2: u64 = 0x9ae16a3b2f90404f;
const K3: u64 = 0xc949d7c7509e6557;

fn load64(s: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(s[i..i + 8].try_into().unwrap())
}

fn load32(s: &[u8], i: usize) -> u64 {
    u32::from_le_bytes(s[i..i + 4].try_into().unwrap()) as u64
}

fn rotate(v: u64, shift: u32) -> u64 {
    if shift == 0 { v } else { v.rotate_right(shift) }
}

fn shift_mix(v: u64) -> u64 {
    v ^ (v >> 47)
}

fn hash_len16(u: u64, v: u64) -> u64 {
    const KMUL: u64 = 0x9ddfea08eb382d69;
    let mut a = (u ^ v).wrapping_mul(KMUL);
    a ^= a >> 47;
    let mut b = (v ^ a).wrapping_mul(KMUL);
    b ^= b >> 47;
    b.wrapping_mul(KMUL)
}

fn hash_len0to16(s: &[u8]) -> u64 {
    let len = s.len();
    if len > 8 {
        let a = load64(s, 0);
        let b = load64(s, len - 8);
        return hash_len16(a, b.wrapping_add(len as u64).rotate_right(len as u32)) ^ b;
    }
    if len >= 4 {
        let a = load32(s, 0);
        return hash_len16((len as u64).wrapping_add(a << 3), load32(s, len - 4));
    }
    if len > 0 {
        let (a, b, c) = (s[0] as u32, s[len >> 1] as u32, s[len - 1] as u32);
        let y = a.wrapping_add(b << 8);
        let z = (len as u32).wrapping_add(c << 2);
        return shift_mix((y as u64).wrapping_mul(K2) ^ (z as u64).wrapping_mul(K3)).wrapping_mul(K2);
    }
    K2
}

fn hash_len17to32(s: &[u8]) -> u64 {
    let len = s.len();
    let a = load64(s, 0).wrapping_mul(K1);
    let b = load64(s, 8);
    let c = load64(s, len - 8).wrapping_mul(K2);
    let d = load64(s, len - 16).wrapping_mul(K0);
    hash_len16(
        rotate(a.wrapping_sub(b), 43).wrapping_add(rotate(c, 30)).wrapping_add(d),
        a.wrapping_add(rotate(b ^ K3, 20)).wrapping_sub(c).wrapping_add(len as u64),
    )
}

fn weak_hash32_seeds(w: u64, x: u64, y: u64, z: u64, mut a: u64, mut b: u64) -> (u64, u64) {
    a = a.wrapping_add(w);
    b = rotate(b.wrapping_add(a).wrapping_add(z), 21);
    let c = a;
    a = a.wrapping_add(x).wrapping_add(y);
    b = b.wrapping_add(rotate(a, 44));
    (a.wrapping_add(z), b.wrapping_add(c))
}

fn weak_hash32_at(s: &[u8], i: usize, a: u64, b: u64) -> (u64, u64) {
    weak_hash32_seeds(load64(s, i), load64(s, i + 8), load64(s, i + 16), load64(s, i + 24), a, b)
}

fn hash_len33to64(s: &[u8]) -> u64 {
    let len = s.len();
    let mut z = load64(s, 24);
    let mut a = load64(s, 0).wrapping_add((len as u64).wrapping_add(load64(s, len - 16)).wrapping_mul(K0));
    let mut b = rotate(a.wrapping_add(z), 52);
    let mut c = rotate(a, 37);
    a = a.wrapping_add(load64(s, 8));
    c = c.wrapping_add(rotate(a, 7));
    a = a.wrapping_add(load64(s, 16));
    let vf = a.wrapping_add(z);
    let vs = b.wrapping_add(rotate(a, 31)).wrapping_add(c);
    a = load64(s, 16).wrapping_add(load64(s, len - 32));
    z = load64(s, len - 8);
    b = rotate(a.wrapping_add(z), 52);
    c = rotate(a, 37);
    a = a.wrapping_add(load64(s, len - 24));
    c = c.wrapping_add(rotate(a, 7));
    a = a.wrapping_add(load64(s, len - 16));
    let wf = a.wrapping_add(z);
    let ws = b.wrapping_add(rotate(a, 31)).wrapping_add(c);
    let r = shift_mix(vf.wrapping_add(ws).wrapping_mul(K2).wrapping_add(wf.wrapping_add(vs).wrapping_mul(K0)));
    shift_mix(r.wrapping_mul(K0).wrapping_add(vs)).wrapping_mul(K2)
}

/// `CityHash64` (CityHash v1.1).
pub fn city_hash64(s: &[u8]) -> u64 {
    let len = s.len();
    if len <= 16 {
        return hash_len0to16(s);
    }
    if len <= 32 {
        return hash_len17to32(s);
    }
    if len <= 64 {
        return hash_len33to64(s);
    }
    let mut x = load64(s, 0);
    let mut y = load64(s, len - 16) ^ K1;
    let mut z = load64(s, len - 56) ^ K0;
    let mut v = weak_hash32_at(s, len - 64, len as u64, y);
    let mut w = weak_hash32_at(s, len - 32, (len as u64).wrapping_mul(K1), K0);
    z = z.wrapping_add(shift_mix(v.1).wrapping_mul(K1));
    x = rotate(z.wrapping_add(x), 39).wrapping_mul(K1);
    y = rotate(y, 33).wrapping_mul(K1);
    let mut left = (len - 1) & !63usize;
    let mut i = 0usize;
    loop {
        x = rotate(x.wrapping_add(y).wrapping_add(v.0).wrapping_add(load64(s, i + 16)), 37).wrapping_mul(K1);
        y = rotate(y.wrapping_add(v.1).wrapping_add(load64(s, i + 48)), 42).wrapping_mul(K1);
        x ^= w.1;
        y ^= v.0;
        z = rotate(z ^ w.0, 33);
        v = weak_hash32_at(s, i, v.1.wrapping_mul(K1), x.wrapping_add(w.0));
        w = weak_hash32_at(s, i + 32, z.wrapping_add(w.1), y);
        std::mem::swap(&mut z, &mut x);
        i += 64;
        left -= 64;
        if left == 0 {
            break;
        }
    }
    hash_len16(
        hash_len16(v.0, w.0).wrapping_add(shift_mix(y).wrapping_mul(K1)).wrapping_add(z),
        hash_len16(v.1, w.1).wrapping_add(x),
    )
}

/// Debugging `--update-lock-check` (USAGE "DEBUGGING OPTIONS"): compare `install_hash`'s computed CityHash
/// with every `TaskBarIDs` value in HKCU / HKLM (Firefox's own hashes), and
/// print the update root of each given path. Exit code 0 iff all match.
pub fn self_check(paths: &[String]) -> i32 {
    let mut ok = 0;
    let mut bad = 0;
    for hive in ["HKCU", "HKLM"] {
        let out = std::process::Command::new("reg")
            .args(["query", &format!(r"{hive}\SOFTWARE\Mozilla\Firefox\TaskBarIDs")])
            .output();
        let Ok(out) = out else { continue };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some(idx) = line.find("REG_SZ") else { continue };
            let name = line[..idx].trim();
            let value = line[idx + "REG_SZ".len()..].trim();
            // Updater xpcshell tests plant non-hash values; not Firefox's.
            if value.is_empty() || !value.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let bytes: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            let computed = format!("{:X}", city_hash64(&bytes));
            if computed == value {
                ok += 1;
            } else {
                bad += 1;
                println!("MISMATCH {hive} {name}: registry {value}, computed {computed}");
            }
        }
    }
    println!("TaskBarIDs: {ok} computed hash(es) match, {bad} mismatch(es)");
    for p in paths {
        for root in update_roots(Path::new(p)) {
            println!("{p} -> {}", root.display());
        }
    }
    if bad == 0 && ok > 0 { 0 } else { 1 }
}

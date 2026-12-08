/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (startup cut 2, partii-backend 2026-12-08): the on-disk tier of the module stencil cache
//! (stencil_cache.rs is the in-memory tier). A module the engine compiled on an earlier start is decoded from its
//! stencil file instead of being parsed again.
//!
//! Where: the folders in the `partii_stencil_cache_dir` pref, set by the embedder only (never from page content):
//! `;`-separated; an entry `ro:<dir>` is read-only (a file baked into an export bundle by our own encoder), every
//! other entry is read and the first such one is written. Nothing is ever read from a URL or from game content.
//!
//! What is trusted (rules 1 and 2): a file is used only when
//! - it has this format's magic and version,
//! - its recorded key equals the key computed now from (the engine build id, the module's URL, start line,
//!   introduction type, sha256 of the source text): a different engine build, URL or source never matches,
//! - its recorded engine build id equals this engine's,
//! - the stencil's length and sha256 match what was recorded at write time (a truncated or damaged file fails here),
//! and only then is it handed to DecodeStencil, whose own XDR build-id check runs as well. Anything else (missing,
//! partial, corrupt, mismatched, unreadable, a failed decode) falls back to compiling the source, silently (one
//! debug line), never panics. A bad file in the writable folder is removed so the next start rewrites it.
//!
//! Writes are atomic: the file is written to `<name>.tmp-<pid>-<n>` in the same folder and renamed over
//! `<key>.stencil`, on a background thread (the main thread only encodes). The source text travels inside the
//! stencil (SpiderMonkey's XDR keeps the ScriptSource), so Function.prototype.toString and error messages work.
//!
//! A read-only folder (`ro:`, an export bundle's `stencils/`) is used only with its `MANIFEST`: one line per file,
//! `<sha256 of the whole file, hex> <size in bytes> <file name>` (`#` lines ignored), written by the export step after
//! the bake. A file not listed, or whose size or sha256 differs, is rejected (Manifest) before the header checks; a
//! folder without a readable MANIFEST is not used. Read-only files are never written or removed.
//!
//! File layout (little-endian): magic `PSTC` + version u32 (1) | key [32] | stencil sha256 [32] | stencil length
//! u64 | build id length u32 + build id bytes | padding to a multiple of 8 | stencil bytes.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"PSTC";
const VERSION: u32 = 1;
/// The writable folder is not written past this size (a rough cap: no eviction yet in the prototype).
const MAX_DIR_BYTES: u64 = 512 << 20;

/// PARTII_STENCIL_DEBUG=1: one stderr line per hit, miss, write and rejection (tests and A/B checks).
pub(crate) fn note(msg: std::fmt::Arguments) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static TIME: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var("PARTII_STENCIL_DEBUG").as_deref() == Ok("1")) {
        // PARTII_STENCIL_DEBUG_TIME=1: " @<unix ms>" at the end (when it happened, against a harness's start time).
        if *TIME.get_or_init(|| std::env::var("PARTII_STENCIL_DEBUG_TIME").as_deref() == Ok("1")) {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            eprintln!("partii-stencil-cache: {msg} @{ms}");
            return;
        }
        eprintln!("partii-stencil-cache: {msg}");
    } else {
        log::debug!("stencil cache: {msg}");
    }
}

pub(crate) struct Folder {
    pub path: PathBuf,
    pub writable: bool,
}

/// The folders from the pref (empty: no disk tier).
pub(crate) fn folders() -> Vec<Folder> {
    // A build that can't name its engine and runtime commit can't tell its own stencils from another build's
    // (script_runtime.rs PARTII_BUILD_ID): the disk tier stays off.
    if !crate::runtime::script_runtime::partii_build_id_is_pinned() {
        return Vec::new();
    }
    let pref = servo_config::pref!(partii_stencil_cache_dir);
    let mut out = Vec::new();
    let mut have_writable = false;
    for part in pref.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        match part.strip_prefix("ro:") {
            Some(ro) => out.push(Folder {
                path: PathBuf::from(ro),
                writable: false,
            }),
            None => {
                out.push(Folder {
                    path: PathBuf::from(part),
                    writable: !have_writable,
                });
                have_writable = true;
            },
        }
    }
    out
}

/// Whether a module at this URL goes to the disk tier: not blob:, data:, about: or javascript: URLs. A blob URL is new
/// on every page load (a fresh UUID), so its key never matches again and each start would only add a file (boat
/// prototype 12-08: one miss and one write per warm run in every game, all blob: modules).
pub(crate) fn cacheable_url(url: &str) -> bool {
    !["blob:", "data:", "about:", "javascript:"]
        .iter()
        .any(|s| url.starts_with(s))
}

/// The cache key: sha256 over the engine build id, URL, start line, introduction type and the source's sha256.
pub(crate) fn key(
    build_id: &[u8],
    url: &str,
    line: u32,
    intro: Option<&str>,
    source: &str,
) -> [u8; 32] {
    let src = Sha256::digest(source.as_bytes());
    let mut h = Sha256::new();
    h.update(b"partii-stencil-key-v1\0");
    h.update((build_id.len() as u64).to_le_bytes());
    h.update(build_id);
    h.update((url.len() as u64).to_le_bytes());
    h.update(url.as_bytes());
    h.update(line.to_le_bytes());
    let intro = intro.unwrap_or("");
    h.update((intro.len() as u64).to_le_bytes());
    h.update(intro.as_bytes());
    h.update(src);
    h.finalize().into()
}

fn hex(k: &[u8; 32]) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn file_name(k: &[u8; 32]) -> String {
    format!("{}.stencil", hex(k))
}

/// The file's bytes for a stencil.
pub(crate) fn pack(k: &[u8; 32], build_id: &[u8], stencil: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(stencil.len() + 128 + build_id.len());
    v.extend_from_slice(MAGIC);
    v.extend_from_slice(&VERSION.to_le_bytes());
    v.extend_from_slice(k);
    v.extend_from_slice(&Sha256::digest(stencil));
    v.extend_from_slice(&(stencil.len() as u64).to_le_bytes());
    v.extend_from_slice(&(build_id.len() as u32).to_le_bytes());
    v.extend_from_slice(build_id);
    while v.len() % 8 != 0 {
        v.push(0);
    }
    v.extend_from_slice(stencil);
    v
}

/// Why a file was not used.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    Short,
    Magic,
    Version,
    Key,
    BuildId,
    Length,
    Hash,
    Manifest,
}

/// The stencil bytes' range in a file's bytes, when the file passes every check (rules 1 and 2).
pub(crate) fn unpack(
    file: &[u8],
    k: &[u8; 32],
    build_id: &[u8],
) -> Result<std::ops::Range<usize>, Reject> {
    let fixed = 4 + 4 + 32 + 32 + 8 + 4;
    if file.len() < fixed {
        return Err(Reject::Short);
    }
    if &file[0..4] != MAGIC {
        return Err(Reject::Magic);
    }
    if u32::from_le_bytes(file[4..8].try_into().unwrap()) != VERSION {
        return Err(Reject::Version);
    }
    if file[8..40] != k[..] {
        return Err(Reject::Key);
    }
    let want_hash = &file[40..72];
    let len = u64::from_le_bytes(file[72..80].try_into().unwrap());
    let id_len = u32::from_le_bytes(file[80..84].try_into().unwrap()) as usize;
    let id_end = fixed.checked_add(id_len).ok_or(Reject::Short)?;
    if file.len() < id_end {
        return Err(Reject::Short);
    }
    if &file[fixed..id_end] != build_id {
        return Err(Reject::BuildId);
    }
    let start = id_end.div_ceil(8) * 8;
    let end = usize::try_from(len)
        .ok()
        .and_then(|l| start.checked_add(l))
        .ok_or(Reject::Length)?;
    if end != file.len() {
        return Err(Reject::Length);
    }
    if Sha256::digest(&file[start..end])[..] != want_hash[..] {
        return Err(Reject::Hash);
    }
    Ok(start..end)
}

/// The first usable stencil for this key in the folders: (the bytes, 8-byte aligned in a Vec<u64>, and its range).
/// A rejected file in the writable folder is removed.
pub(crate) fn read(
    folders: &[Folder],
    k: &[u8; 32],
    build_id: &[u8],
) -> Option<(Vec<u64>, std::ops::Range<usize>)> {
    let name = file_name(k);
    for f in folders {
        let p = f.path.join(&name);
        let Ok(bytes) = fs::read(&p) else { continue };
        let checked = if f.writable {
            unpack(&bytes, k, build_id)
        } else {
            match manifest(&f.path) {
                None => continue,
                Some(m) => match m.get(&name) {
                    Some((sha, size))
                        if *size == bytes.len() as u64 && *sha == Sha256::digest(&bytes)[..] =>
                    {
                        unpack(&bytes, k, build_id)
                    },
                    _ => Err(Reject::Manifest),
                },
            }
        };
        match checked {
            Ok(r) => {
                // Copy into u64 storage: XDR wants the stencil 8-byte aligned (the range start is a multiple of 8).
                let mut words = vec![0u64; bytes.len().div_ceil(8)];
                let dst = unsafe_bytes_mut(&mut words);
                dst[..bytes.len()].copy_from_slice(&bytes);
                return Some((words, r));
            },
            Err(why) => {
                note(format_args!("reject {} ({why:?})", p.display()));
                if f.writable {
                    let _ = fs::remove_file(&p);
                }
            },
        }
    }
    None
}

type Manifest = HashMap<String, ([u8; 32], u64)>;

/// A read-only folder's MANIFEST (parsed once per folder per process), or None when it has none or it doesn't parse.
fn manifest(dir: &Path) -> Option<Arc<Manifest>> {
    static SEEN: Mutex<Option<HashMap<PathBuf, Option<Arc<Manifest>>>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_with(HashMap::new)
        .entry(dir.to_path_buf())
        .or_insert_with(|| {
            let m = fs::read_to_string(dir.join("MANIFEST"))
                .ok()
                .and_then(|t| parse_manifest(&t));
            if m.is_none() {
                note(format_args!(
                    "no usable MANIFEST in {}: folder not used",
                    dir.display()
                ));
            }
            m.map(Arc::new)
        })
        .clone()
}

pub(crate) fn parse_manifest(text: &str) -> Option<Manifest> {
    let mut m = HashMap::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let mut it = line.split_whitespace();
        let (sha, size, name) = (it.next()?, it.next()?, it.next()?);
        if it.next().is_some() || sha.len() != 64 || name.contains('/') || name.contains('\\') {
            return None;
        }
        let mut d = [0u8; 32];
        for (i, b) in d.iter_mut().enumerate() {
            *b = u8::from_str_radix(sha.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        m.insert(name.to_owned(), (d, size.parse().ok()?));
    }
    Some(m)
}

/// The bytes of a u64 buffer.
#[expect(unsafe_code)]
pub(crate) fn bytes_of(words: &[u64]) -> &[u8] {
    // SAFETY: u8 has no alignment or validity requirements; the length covers exactly the words.
    unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 8) }
}

#[expect(unsafe_code)]
fn unsafe_bytes_mut(words: &mut [u64]) -> &mut [u8] {
    // SAFETY: as bytes_of.
    unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, words.len() * 8) }
}

static TMP: AtomicU64 = AtomicU64::new(0);

/// Writes the file atomically (temp file + rename), on the calling thread (the encoder's). The writable folder only; skipped when
/// it is over MAX_DIR_BYTES or can't be created.
pub(crate) fn write_blocking(folders: &[Folder], k: &[u8; 32], build_id: &[u8], stencil: Vec<u8>) {
    let Some(dir) = folders.iter().find(|f| f.writable).map(|f| f.path.clone()) else {
        return;
    };
    let file = pack(k, build_id, &stencil);
    drop(stencil);
    match write_now(&dir, k, &file) {
        Ok(true) => note(format_args!(
            "write {} ({} bytes)",
            file_name(k),
            file.len()
        )),
        Ok(false) => note(format_args!(
            "write skipped: {} over the size cap",
            dir.display()
        )),
        Err(e) => note(format_args!("write to {} failed: {e}", dir.display())),
    }
}

/// Ok(false): skipped (the folder is over MAX_DIR_BYTES).
pub(crate) fn write_now(dir: &Path, k: &[u8; 32], file: &[u8]) -> std::io::Result<bool> {
    fs::create_dir_all(dir)?;
    let used: u64 = fs::read_dir(dir)?
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum();
    if used + file.len() as u64 > MAX_DIR_BYTES {
        return Ok(false);
    }
    let name = file_name(k);
    let tmp = dir.join(format!(
        "{name}.tmp-{}-{}",
        std::process::id(),
        TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(file)?;
        f.sync_data()?;
        fs::rename(&tmp, dir.join(&name))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_every_rejection() {
        let id = b"engine-1".to_vec();
        let k = key(&id, "http://x/a.js", 1, Some("srcScript"), "let a = 1;");
        let st: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let f = pack(&k, &id, &st);
        let r = unpack(&f, &k, &id).unwrap();
        assert_eq!(&f[r.clone()], &st[..]);
        assert_eq!(r.start % 8, 0);
        // another source, URL or engine: another key
        assert_ne!(
            k,
            key(&id, "http://x/a.js", 1, Some("srcScript"), "let a = 2;")
        );
        assert_ne!(
            k,
            key(&id, "http://x/b.js", 1, Some("srcScript"), "let a = 1;")
        );
        assert_ne!(
            k,
            key(
                b"engine-2",
                "http://x/a.js",
                1,
                Some("srcScript"),
                "let a = 1;"
            )
        );
        assert_eq!(unpack(&f, &k, b"engine-2"), Err(Reject::BuildId));
        let k2 = key(&id, "http://x/b.js", 1, None, "");
        assert_eq!(unpack(&f, &k2, &id), Err(Reject::Key));
        // truncated anywhere, garbage, a flipped stencil byte, a trailing byte
        for cut in [0, 3, 10, 50, 83, 90, f.len() - 1] {
            assert!(unpack(&f[..cut], &k, &id).is_err(), "cut {cut}");
        }
        assert_eq!(unpack(&[0x5a; 4096], &k, &id), Err(Reject::Magic));
        let mut bad = f.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(unpack(&bad, &k, &id), Err(Reject::Hash));
        let mut long = f.clone();
        long.push(0);
        assert_eq!(unpack(&long, &k, &id), Err(Reject::Length));
    }

    #[test]
    fn atomic_write_then_read_and_bad_files_removed() {
        let dir = std::env::temp_dir().join(format!("stencil-disk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let id = b"engine-1".to_vec();
        let k = key(&id, "http://x/a.js", 1, None, "x");
        let st = vec![7u8; 333];
        write_now(&dir, &k, &pack(&k, &id, &st)).unwrap();
        let folders = vec![Folder {
            path: dir.clone(),
            writable: true,
        }];
        let (w, r) = read(&folders, &k, &id).unwrap();
        assert_eq!(&bytes_of(&w)[r], &st[..]);
        assert!(
            fs::read_dir(&dir).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp-"))
        );
        // a truncated file: not used, removed from the writable folder; a read-only folder's file is left alone
        let p = dir.join(file_name(&k));
        let full = fs::read(&p).unwrap();
        fs::write(&p, &full[..full.len() / 2]).unwrap();
        assert!(read(&folders, &k, &id).is_none());
        assert!(!p.exists());
        fs::write(&p, b"garbage").unwrap();
        let ro = vec![Folder {
            path: dir.clone(),
            writable: false,
        }];
        assert!(read(&ro, &k, &id).is_none());
        assert!(p.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_load_urls_are_not_cached() {
        assert!(cacheable_url("http://127.0.0.1:8000/a.js"));
        assert!(cacheable_url("tauri://localhost/assets/index.js"));
        assert!(cacheable_url("file:///x/a.mjs"));
        for u in [
            "blob:http://127.0.0.1:8000/0e1f-uuid",
            "data:text/javascript,1",
            "about:blank",
            "javascript:1",
        ] {
            assert!(!cacheable_url(u), "{u}");
        }
    }

    #[test]
    fn read_only_folder_needs_its_manifest() {
        let hexs = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let id = b"engine-1".to_vec();
        let k = key(&id, "http://x/m.js", 1, None, "y");
        let file = pack(&k, &id, &[9u8; 200]);
        let name = file_name(&k);
        let mk = |tag: &str, manifest: Option<String>| {
            let d = std::env::temp_dir().join(format!("stencil-ro-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(&name), &file).unwrap();
            if let Some(m) = manifest {
                fs::write(d.join("MANIFEST"), m).unwrap();
            }
            d
        };
        let good = format!(
            "# baked\n{} {} {name}\n",
            hexs(&Sha256::digest(&file)),
            file.len()
        );
        let cases = [
            ("good", Some(good), true),
            ("none", None, false),
            (
                "size",
                Some(format!(
                    "{} {} {name}\n",
                    hexs(&Sha256::digest(&file)),
                    file.len() + 1
                )),
                false,
            ),
            (
                "sha",
                Some(format!("{} {} {name}\n", "0".repeat(64), file.len())),
                false,
            ),
            ("unlisted", Some(String::new()), false),
            ("bad", Some("nonsense\n".into()), false),
        ];
        for (tag, m, ok) in cases {
            let d = mk(tag, m);
            let ro = vec![Folder {
                path: d.clone(),
                writable: false,
            }];
            assert_eq!(read(&ro, &k, &id).is_some(), ok, "{tag}");
            assert!(
                d.join(&name).exists(),
                "{tag}: a read-only file is never removed"
            );
            let _ = fs::remove_dir_all(&d);
        }
        assert!(parse_manifest("ab 1 x").is_none());
    }
}

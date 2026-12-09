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
//! - it has this format's magic and version (2; a version-1 file is rejected: Version),
//! - its recorded key equals the key computed now from (the engine build id, the module's URL, start line,
//!   introduction type, the source's length and its first PREFIX bytes): a cheap key, so a hit can be found without
//!   hashing the whole source on the script thread,
//! - its recorded engine build id equals this engine's,
//! - the stencil's length and sha256 match what was recorded at write time (a truncated or damaged file fails here),
//! and only then is it handed to DecodeStencil, whose own XDR build-id check runs as well; and the decoded stencil is
//! used only when the full source's sha256, recorded in the file at write time, equals the sha256 of the source now
//! (computed on the verifier thread while the stencil bytes are checked and decoded; `find` waits for it before
//! returning a hit, so a stencil is never instantiated unverified). Two sources with the same length and prefix share
//! a key but never a hit: the verify fails (Source). Anything else (missing, partial, corrupt, mismatched, unreadable,
//! a failed decode or verify) falls back to compiling the source, silently (one debug line), never panics. A bad file
//! in the writable folder is removed so the next start rewrites it.
//!
//! First launch (v6): when the folders hold no entry at all (`has_entries`: the writable folder missing or without a
//! `.stencil` file, a read-only folder without a non-empty MANIFEST; checked once per folder per process and set
//! again after this process writes there), `find` returns Skipped without computing a key or reading anything; the
//! key and the full-source hash for the write are computed on the encoder thread.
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
//! File layout (little-endian): magic `PSTC` + version u32 (2) | key [32] | stencil sha256 [32] | stencil length
//! u64 | build id length u32 + build id bytes | full-source sha256 [32] | padding to a multiple of 8 | stencil bytes.
//! (The build id stays at byte 84, as in version 1.)

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"PSTC";
const VERSION: u32 = 2;
/// The key covers this many leading source bytes (and the length); the full source is verified on a hit.
pub(crate) const PREFIX: usize = 4096;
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

/// The cache key (cheap: no pass over the whole source): sha256 over the engine build id, URL, start line,
/// introduction type, the source's length and its first PREFIX bytes. A hit is verified against `source_hash`.
pub(crate) fn key(
    build_id: &[u8],
    url: &str,
    line: u32,
    intro: Option<&str>,
    source: &str,
) -> [u8; 32] {
    let prefix = &source.as_bytes()[..source.len().min(PREFIX)];
    let mut h = Sha256::new();
    h.update(b"partii-stencil-key-v2\0");
    h.update((build_id.len() as u64).to_le_bytes());
    h.update(build_id);
    h.update((url.len() as u64).to_le_bytes());
    h.update(url.as_bytes());
    h.update(line.to_le_bytes());
    let intro = intro.unwrap_or("");
    h.update((intro.len() as u64).to_le_bytes());
    h.update(intro.as_bytes());
    h.update((source.len() as u64).to_le_bytes());
    h.update(prefix);
    h.finalize().into()
}

/// The full source's sha256 (recorded at write time on the encoder thread, checked on a hit on the verifier thread).
pub(crate) fn source_hash(source: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"partii-stencil-src-v2\0");
    h.update(source.as_bytes());
    h.finalize().into()
}

fn hex(k: &[u8; 32]) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn file_name(k: &[u8; 32]) -> String {
    format!("{}.stencil", hex(k))
}

/// The file's bytes for a stencil.
pub(crate) fn pack(k: &[u8; 32], build_id: &[u8], src_hash: &[u8; 32], stencil: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(stencil.len() + 160 + build_id.len());
    v.extend_from_slice(MAGIC);
    v.extend_from_slice(&VERSION.to_le_bytes());
    v.extend_from_slice(k);
    v.extend_from_slice(&Sha256::digest(stencil));
    v.extend_from_slice(&(stencil.len() as u64).to_le_bytes());
    v.extend_from_slice(&(build_id.len() as u32).to_le_bytes());
    v.extend_from_slice(build_id);
    v.extend_from_slice(src_hash);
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
    /// The full source differs from the one the stencil was made from (same key: same length and prefix).
    Source,
}

/// A file's header, checked (everything but the stencil bytes' sha256).
pub(crate) struct Header {
    pub range: std::ops::Range<usize>,
    pub stencil_hash: [u8; 32],
    pub source_hash: [u8; 32],
}

/// The stencil bytes' range in a file's bytes, when the file passes every check (rules 1 and 2), with the recorded
/// full-source hash (checked by the caller against the source).
#[cfg(test)]
pub(crate) fn unpack(
    file: &[u8],
    k: &[u8; 32],
    build_id: &[u8],
) -> Result<(std::ops::Range<usize>, [u8; 32]), Reject> {
    let h = unpack_header(file, k, build_id)?;
    check_stencil(file, &h)?;
    Ok((h.range, h.source_hash))
}

/// The stencil bytes' sha256 against the header's.
pub(crate) fn check_stencil(file: &[u8], h: &Header) -> Result<(), Reject> {
    if Sha256::digest(&file[h.range.clone()])[..] != h.stencil_hash[..] {
        return Err(Reject::Hash);
    }
    Ok(())
}

/// Every header check (magic, version, key, build id, length); not the stencil bytes' sha256.
pub(crate) fn unpack_header(file: &[u8], k: &[u8; 32], build_id: &[u8]) -> Result<Header, Reject> {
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
    let stencil_hash: [u8; 32] = file[40..72].try_into().unwrap();
    let len = u64::from_le_bytes(file[72..80].try_into().unwrap());
    let id_len = u32::from_le_bytes(file[80..84].try_into().unwrap()) as usize;
    let id_end = fixed.checked_add(id_len).ok_or(Reject::Short)?;
    if file.len() < id_end {
        return Err(Reject::Short);
    }
    if &file[fixed..id_end] != build_id {
        return Err(Reject::BuildId);
    }
    let src_end = id_end + 32;
    if file.len() < src_end {
        return Err(Reject::Short);
    }
    let source_hash: [u8; 32] = file[id_end..src_end].try_into().unwrap();
    let start = src_end.div_ceil(8) * 8;
    let end = usize::try_from(len)
        .ok()
        .and_then(|l| start.checked_add(l))
        .ok_or(Reject::Length)?;
    if end != file.len() {
        return Err(Reject::Length);
    }
    Ok(Header {
        range: start..end,
        stencil_hash,
        source_hash,
    })
}

/// A file that passed the header checks and the stencil bytes' sha256, with its source verify running.
pub(crate) struct Found {
    /// The file's bytes, 8-byte aligned (XDR wants the stencil aligned; the range start is a multiple of 8).
    pub words: Vec<u64>,
    pub range: std::ops::Range<usize>,
    pub path: PathBuf,
    pub writable: bool,
    verify: Verify,
}

thread_local!(static READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });

/// How many times this thread called `read` (tests: the first-launch skip makes none).
#[cfg(test)]
pub(crate) fn reads_on_this_thread() -> u64 {
    READS.with(|r| r.get())
}

/// The first file for this key in the folders that passes the header checks and the stencil bytes' sha256 (the
/// full-source verify is started on the verifier thread as soon as the header is read, and waited for by `find`).
/// A rejected file in the writable folder is removed.
pub(crate) fn read(
    folders: &[Folder],
    k: &[u8; 32],
    build_id: &[u8],
    source: &Arc<str>,
) -> Option<Found> {
    READS.with(|r| r.set(r.get() + 1));
    let name = file_name(k);
    for f in folders {
        let p = f.path.join(&name);
        let Ok(bytes) = fs::read(&p) else { continue };
        if !f.writable {
            match manifest(&f.path) {
                None => continue,
                Some(m) => match m.get(&name) {
                    Some((sha, size))
                        if *size == bytes.len() as u64 && *sha == Sha256::digest(&bytes)[..] => {},
                    _ => {
                        note(format_args!("reject {} ({:?})", p.display(), Reject::Manifest));
                        continue;
                    },
                },
            }
        }
        let checked = unpack_header(&bytes, k, build_id).and_then(|h| {
            // The source verify runs while the stencil bytes are hashed here and decoded by the caller.
            let verify = Verify::start(source.clone(), h.source_hash);
            check_stencil(&bytes, &h).map(|()| (h.range, verify))
        });
        match checked {
            Ok((range, verify)) => {
                let mut words = vec![0u64; bytes.len().div_ceil(8)];
                let dst = unsafe_bytes_mut(&mut words);
                dst[..bytes.len()].copy_from_slice(&bytes);
                return Some(Found {
                    words,
                    range,
                    path: p,
                    writable: f.writable,
                    verify,
                });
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

/// The full-source verify of a hit: on the verifier thread (one per process, started on first use), or inline when it
/// can't start.
enum Verify {
    Pending(mpsc::Receiver<bool>),
    Done(bool),
}

struct VerifyJob {
    source: Arc<str>,
    want: [u8; 32],
    reply: mpsc::SyncSender<bool>,
}

impl Verify {
    fn start(source: Arc<str>, want: [u8; 32]) -> Verify {
        static TX: Mutex<Option<mpsc::Sender<VerifyJob>>> = Mutex::new(None);
        let mut tx = TX.lock().unwrap_or_else(|e| e.into_inner());
        if tx.is_none() {
            let (t, rx) = mpsc::channel::<VerifyJob>();
            let spawned = std::thread::Builder::new()
                .name("StencilVerify".into())
                .spawn(move || {
                    for j in rx {
                        // The caller may have stopped waiting (a failed stencil check): the send fails, ignored.
                        let _ = j.reply.send(source_hash(&j.source) == j.want);
                    }
                })
                .is_ok();
            if spawned {
                *tx = Some(t);
            }
        }
        let (reply, rx) = mpsc::sync_channel(1);
        let job = VerifyJob {
            source,
            want,
            reply,
        };
        let job = match tx.as_ref() {
            Some(t) => match t.send(job) {
                Ok(()) => return Verify::Pending(rx),
                Err(mpsc::SendError(j)) => j,
            },
            None => job,
        };
        Verify::Done(source_hash(&job.source) == job.want)
    }

    fn wait(self) -> bool {
        match self {
            Verify::Pending(rx) => rx.recv().unwrap_or(false),
            Verify::Done(ok) => ok,
        }
    }
}

/// Whether the folders hold any entry at all (once per folder per process; a write by this process sets it again).
/// False: a first launch, nothing to look up.
pub(crate) fn has_entries(folders: &[Folder]) -> bool {
    let mut seen = SEEN_ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(HashMap::new);
    folders.iter().any(|f| {
        *seen.entry(f.path.clone()).or_insert_with(|| {
            if f.writable {
                fs::read_dir(&f.path).is_ok_and(|mut d| {
                    d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".stencil")))
                })
            } else {
                manifest(&f.path).is_some_and(|m| !m.is_empty())
            }
        })
    })
}

static SEEN_ENTRIES: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);

fn mark_has_entries(dir: &Path) {
    let mut seen = SEEN_ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_with(HashMap::new)
        .insert(dir.to_path_buf(), true);
}

/// What `find` did.
pub(crate) enum Lookup<T> {
    /// First launch (no entry in any folder): no key, no read.
    Skipped,
    /// Looked up, nothing usable (missing, rejected, decode failed or source verify failed).
    Missed,
    /// Decoded and verified.
    Hit(T),
}

/// The disk tier's lookup for one module, on the script thread: the first-launch skip, else the cheap key, the read
/// and stencil check, `decode` (the caller's DecodeStencil) in parallel with the full-source verify, which must succeed
/// before a hit is returned. A decoded value whose verify fails goes to `discard`. Debug lines: "skip (no cache for
/// origin)", "lookup" (key and read times), "hit"/"decode failed"/"reject ... (Source)".
#[expect(clippy::too_many_arguments)]
pub(crate) fn find<T>(
    folders: &[Folder],
    build_id: &[u8],
    url: &str,
    line: u32,
    intro: Option<&str>,
    source: &Arc<str>,
    decode: impl FnOnce(&[u8]) -> Option<T>,
    discard: impl FnOnce(T),
) -> Lookup<T> {
    if !has_entries(folders) {
        note(format_args!("skip (no cache for origin) {url}"));
        return Lookup::Skipped;
    }
    let t_key = Instant::now();
    let k = key(build_id, url, line, intro, source);
    let key_us = t_key.elapsed().as_micros();
    let t_read = Instant::now();
    let found = read(folders, &k, build_id, source);
    note(format_args!(
        "lookup {url}: key {key_us} us over {} source bytes, read {} us ({})",
        source.len(),
        t_read.elapsed().as_micros(),
        if found.is_some() { "found" } else { "none" }
    ));
    let Some(f) = found else {
        return Lookup::Missed;
    };
    let decoded = decode(&bytes_of(&f.words)[f.range.clone()]);
    let t_wait = Instant::now();
    let ok = f.verify.wait();
    let wait_us = t_wait.elapsed().as_micros();
    match (decoded, ok) {
        (Some(v), true) => {
            note(format_args!("hit {url} (verify wait {wait_us} us)"));
            Lookup::Hit(v)
        },
        (decoded, false) => {
            if let Some(v) = decoded {
                discard(v);
            }
            note(format_args!("reject {} ({:?})", f.path.display(), Reject::Source));
            if f.writable {
                let _ = fs::remove_file(&f.path);
            }
            Lookup::Missed
        },
        (None, true) => {
            note(format_args!("decode failed {url}"));
            Lookup::Missed
        },
    }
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
pub(crate) fn write_blocking(
    folders: &[Folder],
    k: &[u8; 32],
    build_id: &[u8],
    src_hash: &[u8; 32],
    stencil: Vec<u8>,
) {
    let Some(dir) = folders.iter().find(|f| f.writable).map(|f| f.path.clone()) else {
        return;
    };
    let file = pack(k, build_id, src_hash, &stencil);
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
    } else {
        // The next page in this process looks this folder up (the first-launch skip no longer applies).
        mark_has_entries(dir);
    }
    res.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(s: &str) -> Arc<str> {
        Arc::from(s)
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("stencil-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trip_and_every_rejection() {
        let id = b"engine-1".to_vec();
        let k = key(&id, "http://x/a.js", 1, Some("srcScript"), "let a = 1;");
        let sh = source_hash("let a = 1;");
        let st: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let f = pack(&k, &id, &sh, &st);
        let (r, got) = unpack(&f, &k, &id).unwrap();
        assert_eq!(&f[r.clone()], &st[..]);
        assert_eq!(got, sh);
        assert_eq!(r.start % 8, 0);
        // the build id stays at byte 84 (the robustness pass flips it there)
        assert_eq!(&f[84..84 + id.len()], &id[..]);
        // another source, URL or engine: another key
        assert_ne!(
            k,
            key(&id, "http://x/a.js", 1, Some("srcScript"), "let a = 2;")
        );
        assert_ne!(
            k,
            key(&id, "http://x/a.js", 1, Some("srcScript"), "let a = 10;")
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
        for cut in [0, 3, 10, 50, 83, 90, 100, f.len() - 1] {
            assert!(unpack(&f[..cut], &k, &id).is_err(), "cut {cut}");
        }
        assert_eq!(unpack(&[0x5a; 4096], &k, &id), Err(Reject::Magic));
        let mut bad = f.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(unpack(&bad, &k, &id), Err(Reject::Hash));
        let mut long = f.clone();
        long.push(0);
        assert_eq!(unpack(&long, &k, &id), Err(Reject::Length));
        // a version-1 file (v5 gate builds) is rejected cleanly
        let mut v1 = f.clone();
        v1[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(unpack(&v1, &k, &id), Err(Reject::Version));
    }

    #[test]
    fn atomic_write_then_read_and_bad_files_removed() {
        let dir = tmp("disk-test");
        let id = b"engine-1".to_vec();
        let s = src("x");
        let k = key(&id, "http://x/a.js", 1, None, &s);
        let st = vec![7u8; 333];
        write_now(&dir, &k, &pack(&k, &id, &source_hash(&s), &st)).unwrap();
        let folders = vec![Folder {
            path: dir.clone(),
            writable: true,
        }];
        let f = read(&folders, &k, &id, &s).unwrap();
        assert_eq!(&bytes_of(&f.words)[f.range.clone()], &st[..]);
        assert!(f.verify.wait());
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
        assert!(read(&folders, &k, &id, &s).is_none());
        assert!(!p.exists());
        fs::write(&p, b"garbage").unwrap();
        let ro = vec![Folder {
            path: dir.clone(),
            writable: false,
        }];
        assert!(read(&ro, &k, &id, &s).is_none());
        assert!(p.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Gate v6 (u1): the cheap key covers the length and the first PREFIX bytes only; a source with the same length
    /// and prefix but another tail shares the key, and must never hit: the full-source verify fails, the decoded
    /// value is discarded, the writable file removed (a read-only one kept), and the module compiles from source.
    #[test]
    fn false_hit_same_prefix_and_length() {
        let id = b"engine-1".to_vec();
        let head = "a".repeat(PREFIX + 100);
        let one = src(&format!("{head}let tail = 1;"));
        let two = src(&format!("{head}let tail = 2;"));
        assert_eq!(one.len(), two.len());
        let (url, line) = ("http://x/big.js", 1);
        let k = key(&id, url, line, None, &one);
        assert_eq!(k, key(&id, url, line, None, &two), "same prefix and length: same key");
        assert_ne!(source_hash(&one), source_hash(&two));
        let st = vec![5u8; 4000];
        for writable in [true, false] {
            let dir = tmp(if writable { "false-hit-rw" } else { "false-hit-ro" });
            let file = pack(&k, &id, &source_hash(&one), &st);
            if writable {
                write_now(&dir, &k, &file).unwrap();
            } else {
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join(file_name(&k)), &file).unwrap();
                let hexs = Sha256::digest(&file)
                    .iter()
                    .map(|x| format!("{x:02x}"))
                    .collect::<String>();
                fs::write(
                    dir.join("MANIFEST"),
                    format!("{hexs} {} {}\n", file.len(), file_name(&k)),
                )
                .unwrap();
            }
            let folders = vec![Folder {
                path: dir.clone(),
                writable,
            }];
            let decoded = std::cell::Cell::new(0);
            let discarded = std::cell::Cell::new(0);
            let r = find(
                &folders,
                &id,
                url,
                line,
                None,
                &two,
                |b| {
                    decoded.set(decoded.get() + 1);
                    Some(b.len())
                },
                |_| discarded.set(discarded.get() + 1),
            );
            assert!(matches!(r, Lookup::Missed), "writable {writable}: never a hit");
            assert_eq!(
                (decoded.get(), discarded.get()),
                (1, 1),
                "decoded in parallel, then discarded"
            );
            assert_eq!(
                dir.join(file_name(&k)).exists(),
                !writable,
                "writable file removed, read-only kept"
            );
            // the right source still hits a good file
            if !writable {
                let r = find(&folders, &id, url, line, None, &one, |b| Some(b.len()), |_| {
                    panic!("discarded a verified hit")
                });
                assert!(matches!(r, Lookup::Hit(n) if n == st.len()));
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Gate v6 (u2): a first launch (writable folder missing or empty) skips the lookup: no key, no read, no decode on
    /// the calling thread. After this process writes there, the next lookup reads and hits.
    #[test]
    fn first_launch_skips_lookup() {
        let id = b"engine-1".to_vec();
        let s = src("export const x = 1;");
        let (url, line) = ("http://x/m.js", 1);
        for empty_but_present in [false, true] {
            let dir = tmp(if empty_but_present { "skip-empty" } else { "skip-missing" });
            if empty_but_present {
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("not-a-stencil.tmp-1-1"), b"x").unwrap();
            }
            let folders = vec![Folder {
                path: dir.clone(),
                writable: true,
            }];
            let reads0 = reads_on_this_thread();
            let r = find(&folders, &id, url, line, None, &s, |_| -> Option<()> {
                panic!("decode on a first launch")
            }, |_| ());
            assert!(matches!(r, Lookup::Skipped));
            assert_eq!(reads_on_this_thread(), reads0, "no read call on a first launch");
            // the encoder writes (key and source hash off the script thread); the next lookup reads and hits
            let k = key(&id, url, line, None, &s);
            write_blocking(&folders, &k, &id, &source_hash(&s), vec![3u8; 64]);
            let r = find(&folders, &id, url, line, None, &s, |b| Some(b.len()), |_| ());
            assert!(matches!(r, Lookup::Hit(64)));
            assert_eq!(reads_on_this_thread(), reads0 + 1);
            let _ = fs::remove_dir_all(&dir);
        }
        // an existing folder with a stencil file (an earlier process wrote it) is looked up from the start
        let dir = tmp("skip-warm");
        let k = key(&id, url, line, None, &s);
        write_now(&dir, &k, &pack(&k, &id, &source_hash(&s), &[1u8; 8])).unwrap();
        if let Some(m) = SEEN_ENTRIES.lock().unwrap().as_mut() {
            m.remove(&dir);
        }
        let folders = vec![Folder {
            path: dir.clone(),
            writable: true,
        }];
        assert!(has_entries(&folders));
        let _ = fs::remove_dir_all(&dir);
        // a read-only folder without a non-empty MANIFEST: nothing to look up
        let ro = tmp("skip-ro");
        fs::create_dir_all(&ro).unwrap();
        fs::write(ro.join("MANIFEST"), "# nothing baked\n").unwrap();
        assert!(!has_entries(&[Folder {
            path: ro.clone(),
            writable: false,
        }]));
        let _ = fs::remove_dir_all(&ro);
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
        let s = src("y");
        let k = key(&id, "http://x/m.js", 1, None, &s);
        let file = pack(&k, &id, &source_hash(&s), &[9u8; 200]);
        let name = file_name(&k);
        let mk = |tag: &str, manifest: Option<String>| {
            let d = tmp(&format!("ro-{tag}"));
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
            assert_eq!(read(&ro, &k, &id, &s).is_some(), ok, "{tag}");
            assert!(
                d.join(&name).exists(),
                "{tag}: a read-only file is never removed"
            );
            let _ = fs::remove_dir_all(&d);
        }
        assert!(parse_manifest("ab 1 x").is_none());
    }
}

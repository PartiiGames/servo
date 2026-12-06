/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (stream trace-writer-thread): the one thread that writes the measurement files
//! (`PARTII_FRAME_TRACE`, `PARTII_GC_STATS`).
//!
//! The threads being measured (main, script, paint, WebRender, WebGL) must never call `write()`
//! or `fsync` on a file: on a busy disk a buffered write can wait for the filesystem journal for
//! seconds (a 9.1 s frame in a boat soak under I/O pressure, 12-06). They hand their bytes to
//! this thread through a bounded channel instead. When the channel is full the chunk is dropped
//! and counted, never waited for. The counts go to `<dir>/tw-<pid>.jsonl` once a second while
//! anything changed, and to stderr at exit (`partii-trace-writer: ...`), so a run knows whether
//! its trace lost data.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};

/// Chunks in flight before new ones are dropped. A traced thread sends about one chunk a second
/// (up to 64 KiB) plus GC-stats lines, so this is minutes of slack for a writer stuck on the disk.
pub const CAPACITY: usize = 4096;

/// A file the writer thread owns: created (with `head` written first) on its first chunk.
#[derive(Clone)]
pub struct Target {
    path: Arc<PathBuf>,
    head: Arc<[u8]>,
}

impl Target {
    pub fn new(path: PathBuf, head: Vec<u8>) -> Self {
        Target {
            path: Arc::new(path),
            head: head.into(),
        }
    }
}

enum Msg {
    Data(Target, Vec<u8>),
    /// Write everything received so far, then answer.
    Sync(Sender<()>),
}

#[derive(Default)]
struct Counts {
    sent: AtomicU64,
    sent_bytes: AtomicU64,
    dropped: AtomicU64,
    dropped_bytes: AtomicU64,
    /// Chunks the writer thread couldn't write (file not created, write error).
    failed: AtomicU64,
    written_bytes: AtomicU64,
}

/// A writer: the sending side and its counts. The process has one (`global`); tests make their own.
pub struct Writer {
    tx: Sender<Msg>,
    counts: Arc<Counts>,
}

impl Writer {
    /// A writer whose thread hasn't started: `start(rx, ...)` runs it (tests hold it back to fill
    /// the channel).
    fn unstarted(capacity: usize) -> (Writer, Receiver<Msg>) {
        let (tx, rx) = bounded(capacity);
        (
            Writer {
                tx,
                counts: Arc::new(Counts::default()),
            },
            rx,
        )
    }

    fn start(&self, rx: Receiver<Msg>, stats: Option<PathBuf>) {
        let counts = self.counts.clone();
        let _ = std::thread::Builder::new()
            .name("PartiiTraceWriter".into())
            .spawn(move || run(rx, counts, stats));
    }

    /// Queues `bytes` for `target`; never blocks. Returns false (and counts it) when dropped.
    pub fn send(&self, target: &Target, bytes: Vec<u8>) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let n = bytes.len() as u64;
        match self.tx.try_send(Msg::Data(target.clone(), bytes)) {
            Ok(()) => {
                self.counts.sent.fetch_add(1, Ordering::Relaxed);
                self.counts.sent_bytes.fetch_add(n, Ordering::Relaxed);
                true
            },
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                self.counts.dropped_bytes.fetch_add(n, Ordering::Relaxed);
                false
            },
        }
    }

    /// Waits up to `timeout` for the writer thread to write everything queued before this call.
    /// Only for exit and tests: a measured thread must not call it.
    pub fn sync(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = bounded(1);
        if self.tx.send_timeout(Msg::Sync(ack_tx), timeout).is_err() {
            return false;
        }
        ack_rx.recv_timeout(timeout).is_ok()
    }

    /// Chunks dropped because the channel was full.
    pub fn dropped(&self) -> u64 {
        self.counts.dropped.load(Ordering::Relaxed)
    }

    /// One line: chunks and bytes sent, dropped, failed, written.
    pub fn summary(&self) -> String {
        summary(&self.counts)
    }
}

fn summary(c: &Counts) -> String {
    format!(
        "{{\"sent\":{},\"sent_bytes\":{},\"dropped\":{},\"dropped_bytes\":{},\"failed\":{},\"written_bytes\":{}}}",
        c.sent.load(Ordering::Relaxed),
        c.sent_bytes.load(Ordering::Relaxed),
        c.dropped.load(Ordering::Relaxed),
        c.dropped_bytes.load(Ordering::Relaxed),
        c.failed.load(Ordering::Relaxed),
        c.written_bytes.load(Ordering::Relaxed)
    )
}

fn run(rx: Receiver<Msg>, counts: Arc<Counts>, stats: Option<PathBuf>) {
    // None: the file couldn't be created (its later chunks count as failed).
    let mut files: HashMap<Arc<PathBuf>, Option<File>> = HashMap::new();
    let mut stats_file = stats.and_then(|p| File::create(p).ok());
    let mut last_line = String::new();
    let mut last_stats = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Msg::Data(target, bytes)) => {
                let file = files.entry(target.path.clone()).or_insert_with(|| {
                    let mut f = File::create(target.path.as_ref()).ok()?;
                    f.write_all(&target.head).ok()?;
                    Some(f)
                });
                match file.as_mut().map(|f| f.write_all(&bytes)) {
                    Some(Ok(())) => {
                        counts
                            .written_bytes
                            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    },
                    _ => {
                        counts.failed.fetch_add(1, Ordering::Relaxed);
                    },
                }
            },
            Ok(Msg::Sync(ack)) => {
                let _ = ack.send(());
            },
            Err(RecvTimeoutError::Timeout) => {},
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_stats.elapsed() >= Duration::from_secs(1) {
            last_stats = Instant::now();
            if let Some(f) = stats_file.as_mut() {
                let line = summary(&counts);
                if line != last_line {
                    let _ = writeln!(f, "{line}");
                    last_line = line;
                }
            }
        }
    }
}

static GLOBAL: OnceLock<Option<Writer>> = OnceLock::new();
static STATS_DIR: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    ["PARTII_FRAME_TRACE", "PARTII_GC_STATS"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|d| !d.is_empty() && d != "0")
        .map(PathBuf::from)
});

/// The process's writer, started on first use (None only if its thread can't be made).
pub fn global() -> Option<&'static Writer> {
    GLOBAL
        .get_or_init(|| {
            let (writer, rx) = Writer::unstarted(CAPACITY);
            let stats = STATS_DIR
                .as_ref()
                .map(|d| d.join(format!("tw-{}.jsonl", std::process::id())));
            writer.start(rx, stats);
            at_exit();
            Some(writer)
        })
        .as_ref()
}

/// Queues `bytes` for `target` on the process's writer (never blocks; dropped and counted when
/// the channel is full).
pub fn send(target: &Target, bytes: Vec<u8>) -> bool {
    global().is_some_and(|w| w.send(target, bytes))
}

extern "C" fn report_at_exit() {
    if let Some(Some(w)) = GLOBAL.get() {
        let synced = w.sync(Duration::from_secs(2));
        eprintln!(
            "partii-trace-writer: {} synced={}",
            w.summary(),
            synced
        );
    }
}

#[cfg(any(unix, windows))]
#[expect(unsafe_code)]
fn at_exit() {
    unsafe extern "C" {
        fn atexit(cb: extern "C" fn()) -> std::os::raw::c_int;
    }
    // SAFETY: registers a plain function with the C runtime; it runs once at normal exit.
    unsafe {
        atexit(report_at_exit);
    }
}

#[cfg(not(any(unix, windows)))]
fn at_exit() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full channel drops new chunks and counts them; it never blocks the sender. What was
    /// queued is written once the writer runs.
    #[test]
    fn drop_and_count() {
        let dir = std::env::temp_dir().join(format!("tw-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.bin");
        let target = Target::new(path.clone(), b"HEAD".to_vec());
        let (w, rx) = Writer::unstarted(3);
        let t = Instant::now();
        let sent: Vec<bool> = (0..10u8).map(|i| w.send(&target, vec![b'a' + i; 4])).collect();
        assert!(t.elapsed() < Duration::from_millis(500), "send blocked");
        assert_eq!(sent.iter().filter(|s| **s).count(), 3);
        assert_eq!(w.dropped(), 7);
        assert!(w.summary().contains("\"dropped\":7,\"dropped_bytes\":28"));
        // Empty chunks are neither sent nor dropped.
        assert!(w.send(&target, Vec::new()));
        assert_eq!(w.dropped(), 7);
        w.start(rx, Some(dir.join("stats.jsonl")));
        assert!(w.sync(Duration::from_secs(5)));
        assert_eq!(std::fs::read(&path).unwrap(), b"HEADaaaabbbbcccc");
        // Room again once the writer drains: nothing more is dropped.
        for i in 0..3u8 {
            assert!(w.send(&target, vec![b'x' + i; 2]));
        }
        assert!(w.sync(Duration::from_secs(5)));
        assert_eq!(w.dropped(), 7);
        assert_eq!(std::fs::read(&path).unwrap(), b"HEADaaaabbbbccccxxyyzz");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

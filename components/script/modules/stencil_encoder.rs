/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (startup cut 2): the disk tier's stencil encoder, one thread per process.
//!
//! A module stencil compiled from source (on any script thread: the page's or a worker's) is queued here with its
//! own reference. The encoder thread waits until no module has been queued for QUIET (the page has loaded and
//! drawn), then encodes one at a time with its own JS::FrontendContext (made, used and destroyed on this thread
//! only; JS::EncodeStencil's FrontendContext form needs no JSContext) and writes the file. No script thread ever
//! encodes (boat v4, 12-08: one encode turn on the script thread took up to 37.6 ms).
//!
//! The stencil's reference count is atomic and encoding only reads it; its source text is behind ScriptSource's
//! own lock. The queued reference keeps the stencil alive until its encode ends.
//!
//! Shutdown (`shutdown`, from JSEngineSetup's drop, before JS_ShutDown): the encoder stops taking work, the waiting
//! stencils are released, and the thread is joined. An encode already running can't be interrupted: it ends (or
//! fails) by itself; if that takes longer than SHUTDOWN_CAP a debug line says so and the join still waits, since
//! JS_ShutDown under a running encode would be unsafe.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use js::jsapi::{Stencil, StencilRelease};

use super::stencil_disk::{self, Folder, note};

/// Encodes wait until no module has been queued for this long.
const QUIET: Duration = Duration::from_millis(500);
/// The encoder thread's stack (its FrontendContext's stack quota is taken from it).
const STACK: usize = 8 << 20;
/// How long shutdown expects the encoder to take to stop (reported when exceeded; the join still waits).
pub(crate) const SHUTDOWN_CAP: Duration = Duration::from_millis(200);

/// A stencil to encode and write, with one reference held until it is encoded or dropped.
/// The key inputs travel with it: the key (stencil_disk::key) and the full-source hash are computed on the encoder
/// thread (gate v6: a first launch does no hashing on the script thread).
pub(crate) struct PendingEncode {
    pub stencil: *mut Stencil,
    pub source: Arc<str>,
    pub url: String,
    pub line: u32,
    pub intro: Option<&'static str>,
    pub build_id: Vec<u8>,
    pub folders: Vec<Folder>,
}

// The stencil's reference count is atomic (mozilla::Atomic) and the encoder only reads the stencil: the reference
// may move to and be released on the encoder thread.
#[expect(unsafe_code)]
unsafe impl Send for PendingEncode {}

impl Drop for PendingEncode {
    #[expect(unsafe_code)]
    fn drop(&mut self) {
        unsafe { StencilRelease(self.stencil) };
    }
}

#[derive(Default)]
struct State {
    queue: VecDeque<PendingEncode>,
    last: Option<Instant>,
    stop: bool,
    exited: bool,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    quiet: Duration,
}

pub(crate) struct Encoder {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Encoder {
    fn start(quiet: Duration) -> Option<Encoder> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            quiet,
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("StencilEncode".into())
            .stack_size(STACK)
            .spawn(move || run(&s))
            .ok()?;
        Some(Encoder {
            shared,
            thread: Some(thread),
        })
    }

    fn push(&self, p: PendingEncode) {
        let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.stop {
            drop(s);
            drop(p);
            return;
        }
        s.queue.push_back(p);
        s.last = Some(Instant::now());
        self.shared.cv.notify_all();
    }

    /// Stops taking work, releases the waiting stencils, waits for a running encode to end and joins the thread.
    /// True when the thread had ended within `cap`.
    fn stop(mut self, cap: Duration) -> bool {
        let t0 = Instant::now();
        let waiting = {
            let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            s.stop = true;
            self.shared.cv.notify_all();
            std::mem::take(&mut s.queue)
        };
        let dropped = waiting.len();
        drop(waiting);
        let mut s = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !s.exited {
            let left = cap.saturating_sub(t0.elapsed());
            if left.is_zero() {
                break;
            }
            s = self
                .shared
                .cv
                .wait_timeout(s, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let within = s.exited;
        drop(s);
        if !within {
            note(format_args!(
                "encoder still encoding {} ms into shutdown: waiting for it",
                cap.as_millis()
            ));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        note(format_args!(
            "encoder stopped in {} ms ({dropped} waiting dropped)",
            t0.elapsed().as_millis()
        ));
        within
    }
}

#[expect(unsafe_code)]
fn run(shared: &Shared) {
    // This thread's own front-end context, never shared (null without the shim: every encode then fails silently).
    let fc = unsafe { script_bindings::stencil_transcode::encoder_context_new(STACK) };
    let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if s.stop {
            break;
        }
        let Some(last) = s.last.filter(|_| !s.queue.is_empty()) else {
            s = shared.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let since = last.elapsed();
        if since < shared.quiet {
            s = shared
                .cv
                .wait_timeout(s, shared.quiet - since)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            continue;
        }
        let Some(p) = s.queue.pop_front() else {
            continue;
        };
        drop(s);
        let t0 = Instant::now();
        let bytes = unsafe { script_bindings::stencil_transcode::encode_with(fc, p.stencil) };
        note(format_args!(
            "encode {} us ({} bytes) on the encoder thread",
            t0.elapsed().as_micros(),
            bytes.as_ref().map_or(0, |b| b.len())
        ));
        match bytes {
            Some(bytes) => {
                let t1 = Instant::now();
                let k = stencil_disk::key(&p.build_id, &p.url, p.line, p.intro, &p.source);
                let sh = stencil_disk::source_hash(&p.source);
                note(format_args!(
                    "hash {} us (key + full-source sha256 over {} bytes) on the encoder thread",
                    t1.elapsed().as_micros(),
                    p.source.len()
                ));
                stencil_disk::write_blocking(&p.folders, &k, &p.build_id, &sh, bytes)
            },
            None => note(format_args!("encode failed: not written")),
        }
        drop(p);
        s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    }
    drop(s);
    unsafe { script_bindings::stencil_transcode::encoder_context_free(fc) };
    let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    s.exited = true;
    shared.cv.notify_all();
}

enum Global {
    NotStarted,
    Running(Encoder),
    Stopped,
}

static GLOBAL: Mutex<Global> = Mutex::new(Global::NotStarted);

/// Queues a stencil for the encoder (started on first use). After shutdown, or if the thread can't start, the
/// stencil is released and nothing is written.
pub(crate) fn enqueue(p: PendingEncode) {
    let mut g = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Global::NotStarted = *g {
        match Encoder::start(QUIET) {
            Some(e) => *g = Global::Running(e),
            None => {
                note(format_args!("encoder thread failed to start: not written"));
                *g = Global::Stopped;
            },
        }
    }
    match &*g {
        Global::Running(e) => e.push(p),
        _ => drop(p),
    }
}

/// Before JS_ShutDown (JSEngineSetup's drop): stops and joins the encoder; later stencils are released unwritten.
pub(crate) fn shutdown() {
    let e = match std::mem::replace(
        &mut *GLOBAL.lock().unwrap_or_else(|e| e.into_inner()),
        Global::Stopped,
    ) {
        Global::Running(e) => Some(e),
        _ => None,
    };
    if let Some(e) = e {
        e.stop(SHUTDOWN_CAP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shutdown while the encoder is in an encode, with more queued: the running encode ends and is written, the
    /// rest are released unwritten, the thread is joined within SHUTDOWN_CAP, and JS_ShutDown (the engine's drop)
    /// runs after it.
    #[test]
    #[expect(unsafe_code)]
    fn shutdown_mid_encode() {
        use script_bindings::stencil_transcode as t;
        assert!(
            t::available(),
            "built without the stencil shim (MOZJS_ARCHIVE)"
        );
        let engine = js::rust::JSEngine::init().unwrap();
        // The runtime's own setup for encoding, which no pref (WASM on or off) changes; nothing else from the
        // runtime start is done here, so this is also the WASM-off case.
        crate::runtime::script_runtime::set_build_id_op();
        let fc = unsafe { t::encoder_context_new(8 << 20) };
        assert!(!fc.is_null());
        // Big enough that one encode takes tens of ms in this unoptimized test build (the release app's largest
        // corpus module encodes in about 25 ms), small enough that the running encode ends within SHUTDOWN_CAP.
        let src: String = (0..3000)
            .map(|i| format!("export function f{i}(a) {{ return [a, {i}, 'f{i}'].join(); }}\n"))
            .collect();
        let s = unsafe { t::compile_module_for_test(fc, &src) };
        assert!(!s.is_null());
        let te = Instant::now();
        let one = unsafe { t::encode_with(fc, s) }.map_or(0, |b| b.len());
        let one_took = te.elapsed();
        assert!(one > 0);
        let dir = std::env::temp_dir().join(format!("stencil-enc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let folders = || {
            vec![Folder {
                path: dir.clone(),
                writable: true,
            }]
        };
        let source: Arc<str> = Arc::from(src.as_str());
        let enc = Encoder::start(Duration::ZERO).unwrap();
        const N: usize = 40;
        for i in 0..N {
            assert!(unsafe { t::add_ref(s) });
            enc.push(PendingEncode {
                stencil: s,
                source: source.clone(),
                url: format!("test://m{i}.js"),
                line: 1,
                intro: None,
                build_id: b"test".to_vec(),
                folders: folders(),
            });
        }
        // Wait until the first encode has started.
        let t0 = Instant::now();
        while enc.shared.state.lock().unwrap().queue.len() == N
            && t0.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_micros(200));
        }
        let t1 = Instant::now();
        let within = enc.stop(SHUTDOWN_CAP);
        let took = t1.elapsed();
        let written = std::fs::read_dir(&dir).map_or(0, |d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".stencil"))
                .count()
        });
        eprintln!(
            "encoder stop took {took:?}, {written} of {N} written (one encode: {one_took:?}, {one} bytes)"
        );
        // Release everything and shut the engine down before any assert, so a failed assert can't leave a stencil
        // alive across JS_ShutDown.
        unsafe {
            StencilRelease(s);
            t::encoder_context_free(fc);
        }
        let _ = std::fs::remove_dir_all(&dir);
        drop(engine);
        assert!(
            within,
            "encoder not stopped within {SHUTDOWN_CAP:?} ({took:?})"
        );
        assert!(written >= 1 && written < N, "{written} of {N} written");
    }
}

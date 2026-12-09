/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (waitasync, 2026-12-08): SpiderMonkey's event-loop dispatch with a delayed dispatch.
//!
//! mozjs's `SetUpEventLoopDispatch` installs no delayed-dispatch callback, and SpiderMonkey calls
//! it for every `Atomics.waitAsync` with a finite, non-zero timeout: a jump to address 0. The
//! C++ half (event_loop_shim.cpp) installs both callbacks; this half holds delayed tasks on one
//! timer thread for the whole process until they are due, then gives them to the caller's
//! `due` hook (which sends them to the event loop of the runtime that made them).
//!
//! Without SpiderMonkey's headers (servo/mozjs's prebuilt archive, see build.rs) the shim is not
//! built: [`available`] is false and the caller keeps mozjs's own dispatch (no delayed dispatch).

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::os::raw::c_void;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use js::glue::DispatchablePointer;
use js::jsapi::JSContext;

/// Called on whichever thread SpiderMonkey dispatches from; must not touch SpiderMonkey.
/// Returns false to refuse the task (SpiderMonkey then fails it itself).
pub type DispatchCallback =
    unsafe extern "C" fn(closure: *mut c_void, ptr: *mut DispatchablePointer) -> bool;
/// The same, for a task to run after `delay_ms`.
pub type DelayedDispatchCallback = unsafe extern "C" fn(
    closure: *mut c_void,
    ptr: *mut DispatchablePointer,
    delay_ms: u32,
) -> bool;

#[cfg(partii_gc_shim)]
unsafe extern "C" {
    fn partii_set_up_event_loop_dispatch(
        cx: *mut JSContext,
        dispatch: DispatchCallback,
        delayed: DelayedDispatchCallback,
        closure: *mut c_void,
    );
    fn partii_release_failed_dispatchable(ptr: *mut DispatchablePointer);
    fn partii_dispatchable_pointer_layout(out: *mut usize);
}

/// Whether the shim was built, and its headers agree that a `DispatchablePointer` is one pointer
/// (the layout mozjs_sys's `DispatchableRun` frees). Checked once per process.
pub fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        #[cfg(partii_gc_shim)]
        {
            let mut layout = [0usize; 2];
            unsafe { partii_dispatchable_pointer_layout(layout.as_mut_ptr()) };
            let ok = layout == [size_of::<*mut c_void>(), align_of::<*mut c_void>()];
            if !ok {
                eprintln!(
                    "[waitasync] delayed dispatch off: the shim sees DispatchablePointer as {layout:?} (size, align)"
                );
            }
            ok
        }
        #[cfg(not(partii_gc_shim))]
        false
    })
}

/// Installs both callbacks on `cx`. Only when [`available`].
///
/// # Safety
/// `cx` is a live context on this thread; `closure` outlives it.
pub unsafe fn set_up(
    cx: *mut JSContext,
    dispatch: DispatchCallback,
    delayed: DelayedDispatchCallback,
    closure: *mut c_void,
) {
    assert!(available());
    #[cfg(partii_gc_shim)]
    unsafe {
        partii_set_up_event_loop_dispatch(cx, dispatch, delayed, closure)
    };
    #[cfg(not(partii_gc_shim))]
    let _ = (cx, dispatch, delayed, closure);
}

/// Gives a task accepted through the delayed callback, and never run, back to SpiderMonkey
/// (`JS::Dispatchable::ReleaseFailedTask`), which frees it.
///
/// # Safety
/// On the context's thread, before the context is destroyed; `ptr` came from the delayed
/// callback and nothing else runs or releases it.
pub unsafe fn release_failed(ptr: *mut DispatchablePointer) {
    #[cfg(partii_gc_shim)]
    unsafe {
        partii_release_failed_dispatchable(ptr)
    };
    #[cfg(not(partii_gc_shim))]
    let _ = ptr;
}

/// A task waiting for its time; `due` is called on the timer thread when it comes.
struct Entry {
    at: Instant,
    seq: u64,
    due: Box<dyn FnOnce() + Send>,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    // BinaryHeap is a max-heap: the earliest (then the first scheduled) is the greatest.
    fn cmp(&self, other: &Self) -> Ordering {
        (other.at, other.seq).cmp(&(self.at, self.seq))
    }
}

#[derive(Default)]
struct Timer {
    heap: BinaryHeap<Entry>,
    seq: u64,
}

fn timer() -> &'static (Mutex<Timer>, Condvar) {
    static T: OnceLock<&'static (Mutex<Timer>, Condvar)> = OnceLock::new();
    T.get_or_init(|| {
        let t: &'static (Mutex<Timer>, Condvar) = Box::leak(Box::default());
        std::thread::Builder::new()
            .name("PartiiDelayedDispatch".into())
            .spawn(move || run_timer(t))
            .expect("spawn the delayed-dispatch timer thread");
        t
    })
}

fn run_timer(t: &'static (Mutex<Timer>, Condvar)) {
    let (lock, cv) = t;
    let mut g = lock.lock().unwrap();
    loop {
        let now = Instant::now();
        match g.heap.peek().map(|e| e.at) {
            None => g = cv.wait(g).unwrap(),
            Some(at) if at > now => g = cv.wait_timeout(g, at - now).unwrap().0,
            Some(_) => {
                let e = g.heap.pop().unwrap();
                drop(g);
                (e.due)();
                g = lock.lock().unwrap();
            },
        }
    }
}

/// Calls `due` on the timer thread once `delay` has passed. `due` must be quick and must not
/// touch SpiderMonkey (it only hands the task to an event loop).
pub fn schedule(delay: Duration, due: Box<dyn FnOnce() + Send>) {
    let (lock, cv) = timer();
    let mut g = lock.lock().unwrap();
    g.seq += 1;
    let seq = g.seq;
    g.heap.push(Entry {
        at: Instant::now() + delay,
        seq,
        due,
    });
    cv.notify_one();
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn timer_fires_in_time_order() {
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        for (ms, tag) in [(60u64, 3), (20, 1), (40, 2), (20, 11)] {
            let tx = tx.clone();
            schedule(
                Duration::from_millis(ms),
                Box::new(move || tx.send((tag, start.elapsed())).unwrap()),
            );
        }
        let got: Vec<_> = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        let tags: Vec<_> = got.iter().map(|g| g.0).collect();
        assert_eq!(tags, [1, 11, 2, 3]);
        for ((_, at), ms) in got.iter().zip([20u64, 20, 40, 60]) {
            assert!(*at >= Duration::from_millis(ms), "fired early: {at:?} < {ms} ms");
        }
    }
}

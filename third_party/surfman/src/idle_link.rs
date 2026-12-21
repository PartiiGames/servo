// Partii fork (third_party/PARTII.md): a display link that stops while nothing is presented.
//
// Why: on macOS each widget surface owns a CVDisplayLink (base/io_surface/surface.rs). Upstream starts it
// when the surface is made and stops it only when the surface goes away, so its thread wakes on every
// vsync (60-120 times a second) for the window's whole life, drawn or not. A Partii game window that
// nobody can see (minimised, or behind a locked console) presents nothing, yet that thread kept the game
// process at 2.55-3.09 % of a core in Partii's macq 3745 (2026-12-20, "occluded" step, bar under 2 %),
// where Linux, which has no display link, idles at about 0.9 %.
//
// The rule: the link's callback counts vsyncs since the last present; at IDLE_STOP of them it asks for a
// stop, which runs on another thread (stopping a link from inside its own callback isn't allowed). A
// present resets the count and starts the link again if it was stopped, before it waits for the next
// vsync. Starts and stops happen under one lock, so a present racing a stop never leaves the link
// stopped while a present waits on it, and the link is never started or stopped twice in a row.
//
// This file is the rule alone, over any `Link`, so it's tested on every platform with a fake one.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// Vsyncs with no present before the link stops: about a quarter to half a second.
pub(crate) const IDLE_STOP: u32 = 30;

/// What the rule needs of a display link.
pub(crate) trait Link {
    fn start(&self);
    fn stop(&self);
}

/// The link's idle state, shared by its callback, the presenting thread and the stopping thread.
pub(crate) struct IdleLink {
    /// Vsyncs since the last present.
    idle: AtomicU32,
    /// Whether the link runs; starts and stops happen only while this is held.
    running: Mutex<bool>,
}

impl IdleLink {
    /// For a link that's running already.
    pub(crate) fn running() -> Self {
        IdleLink {
            idle: AtomicU32::new(0),
            running: Mutex::new(true),
        }
    }

    /// From the link's callback, once per vsync: true exactly when this vsync reaches IDLE_STOP, so the
    /// caller asks for one stop (`stop_if_idle`, on another thread) per idle stretch.
    pub(crate) fn vsync(&self) -> bool {
        self.idle.fetch_add(1, Ordering::AcqRel) + 1 == IDLE_STOP
    }

    /// The stop the callback asked for: only if no present came since, and only if it still runs.
    pub(crate) fn stop_if_idle(&self, link: &impl Link) {
        let mut running = self.running.lock().unwrap();
        if *running && self.idle.load(Ordering::Acquire) >= IDLE_STOP {
            link.stop();
            *running = false;
        }
    }

    /// A present: the count starts again, and a stopped link starts, before the present waits for a vsync.
    pub(crate) fn present(&self, link: &impl Link) {
        let mut running = self.running.lock().unwrap();
        self.idle.store(0, Ordering::Release);
        if !*running {
            link.start();
            *running = true;
        }
    }

    /// Whether the link runs now (tests).
    #[cfg(test)]
    fn is_running(&self) -> bool {
        *self.running.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    /// A fake link: counts starts and stops, and fails on a start while running or a stop while stopped.
    struct Fake {
        on: AtomicBool,
        starts: AtomicU32,
        stops: AtomicU32,
    }

    impl Fake {
        fn new() -> Self {
            Fake {
                on: AtomicBool::new(true),
                starts: AtomicU32::new(0),
                stops: AtomicU32::new(0),
            }
        }
    }

    impl Link for Fake {
        fn start(&self) {
            assert!(!self.on.swap(true, Ordering::SeqCst), "started while running");
            self.starts.fetch_add(1, Ordering::SeqCst);
        }
        fn stop(&self) {
            assert!(self.on.swap(false, Ordering::SeqCst), "stopped while stopped");
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn no_present_for_idle_stop_vsyncs_stops_it() {
        let (l, f) = (IdleLink::running(), Fake::new());
        for i in 1..IDLE_STOP {
            assert!(!l.vsync(), "asked for a stop at vsync {i}");
        }
        assert!(l.vsync(), "no stop asked at vsync {IDLE_STOP}");
        l.stop_if_idle(&f);
        assert!(!l.is_running());
        assert_eq!(f.stops.load(Ordering::SeqCst), 1);
        // Later vsyncs (a callback already running when it stopped) ask nothing more.
        for _ in 0..100 {
            assert!(!l.vsync());
        }
    }

    #[test]
    fn presenting_every_few_vsyncs_never_stops_it() {
        let (l, f) = (IdleLink::running(), Fake::new());
        for _ in 0..1000 {
            for _ in 0..(IDLE_STOP - 1) {
                assert!(!l.vsync());
            }
            l.present(&f);
        }
        assert!(l.is_running());
        assert_eq!((f.starts.load(Ordering::SeqCst), f.stops.load(Ordering::SeqCst)), (0, 0));
    }

    #[test]
    fn a_present_starts_a_stopped_link_once() {
        let (l, f) = (IdleLink::running(), Fake::new());
        for _ in 0..IDLE_STOP {
            l.vsync();
        }
        l.stop_if_idle(&f);
        l.present(&f);
        l.present(&f);
        assert!(l.is_running());
        assert_eq!((f.starts.load(Ordering::SeqCst), f.stops.load(Ordering::SeqCst)), (1, 1));
        // And it can stop again after another idle stretch.
        let mut asked = 0;
        for _ in 0..IDLE_STOP {
            asked += l.vsync() as u32;
        }
        assert_eq!(asked, 1);
        l.stop_if_idle(&f);
        assert_eq!(f.stops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_present_between_the_ask_and_the_stop_keeps_it_running() {
        let (l, f) = (IdleLink::running(), Fake::new());
        for _ in 0..IDLE_STOP {
            l.vsync();
        }
        // The stop was asked; a present comes before the stopping thread runs.
        l.present(&f);
        l.stop_if_idle(&f);
        assert!(l.is_running());
        assert_eq!((f.starts.load(Ordering::SeqCst), f.stops.load(Ordering::SeqCst)), (0, 0));
    }

    #[test]
    fn racing_presents_vsyncs_and_stops_never_double_start_or_stop() {
        // The fake panics on a double start or stop; after the race, a present leaves it running.
        let l = Arc::new(IdleLink::running());
        let f = Arc::new(Fake::new());
        let mut threads = Vec::new();
        for t in 0..4 {
            let (l, f) = (l.clone(), f.clone());
            threads.push(std::thread::spawn(move || {
                for i in 0..20_000u32 {
                    match (t, i % 7) {
                        (0, _) | (1, 0..=3) => {
                            if l.vsync() {
                                l.stop_if_idle(&*f);
                            }
                        },
                        (2, 0) | (3, 0) => l.present(&*f),
                        _ => l.stop_if_idle(&*f),
                    }
                }
            }));
        }
        for t in threads {
            t.join().expect("a start while running or a stop while stopped");
        }
        l.present(&*f);
        assert!(l.is_running() && f.on.load(Ordering::SeqCst));
        let (starts, stops) = (f.starts.load(Ordering::SeqCst), f.stops.load(Ordering::SeqCst));
        assert_eq!(starts, stops, "every stop was followed by exactly one start");
    }
}

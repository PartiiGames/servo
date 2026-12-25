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
use std::sync::{Mutex, Weak};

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

/// A display link the embedder can start ahead of a present ([`wake_display_links`]), listen to and re-target.
pub(crate) trait Wake: Send + Sync {
    fn wake(&self);
    /// The view (NSView pointer) whose surface owns this link; 0 for a test fake.
    fn view(&self) -> usize {
        0
    }
    fn set_listener(&self, _listener: Option<VsyncListener>) {}
    fn set_display(&self, _display_id: u32) {}
}

/// One vsync of a view's display link, as its callback saw it.
#[derive(Clone, Copy, Debug)]
pub struct Vsync {
    /// The display's actual refresh period now (CVDisplayLink's output time stamp: 59.94, 120, 144 or 165 Hz, or
    /// a power-saving lower rate), in nanoseconds; 0 when the link didn't say.
    pub period_ns: u64,
}

/// Called on the display link's own thread at every vsync while the link runs: keep it short.
pub type VsyncListener = std::sync::Arc<dyn Fn(Vsync) + Send + Sync>;

fn with_view(view: usize, f: impl Fn(&dyn Wake)) -> bool {
    let links: Vec<_> = LINKS.lock().unwrap().iter().filter_map(|l| l.upgrade()).collect();
    let mut found = false;
    for l in links.iter().filter(|l| l.view() == view) {
        f(&**l);
        found = true;
    }
    found
}

/// Partii fork: `listener` is called at every vsync of the display link of `view` (an NSView pointer, the one the
/// rendering context was made for), or no longer (None). False when that view has no display link (yet): the link
/// is made with the view's first widget surface. The embedder drives frame starts from it (tauri-runtime
/// display_clock.rs), on the same clock the present waits on.
pub fn set_vsync_listener(view: usize, listener: Option<VsyncListener>) -> bool {
    with_view(view, |l| l.set_listener(listener.clone()))
}

/// Partii fork: a frame is wanted on `view`: its link starts if it was stopped, and its idle count starts again,
/// so a page that asks for frames keeps its link running even when a frame paints nothing.
pub fn want_vsync(view: usize) -> bool {
    with_view(view, |l| l.wake())
}

/// Partii fork: the window of `view` is on another display now (CGDirectDisplayID, winit's monitor native id):
/// its link follows it, so vsyncs and the present's wait come from the display the window is on.
pub fn set_display(view: usize, display_id: u32) -> bool {
    with_view(view, |l| l.set_display(display_id))
}

/// Every live display link of this process (base/io_surface/surface.rs registers each one it makes).
static LINKS: Mutex<Vec<Weak<dyn Wake>>> = Mutex::new(Vec::new());

/// A new display link: kept while it lives (dead ones are dropped here).
pub(crate) fn register(link: Weak<dyn Wake>) {
    let mut links = LINKS.lock().unwrap();
    links.retain(|l| l.strong_count() > 0);
    links.push(link);
}

/// Partii fork: start every stopped display link now, as a present would, and restart each one's idle
/// count. The embedder calls it when a window comes back in sight, before its first frame is made: the
/// link then runs by the time that frame is presented, so the present waits for one vsync, not for a
/// link that has to start first (macq 3810, 12-24: 29.7 ms from show to first frame at 120 Hz). Returns
/// how many links it looked at; a no-op (0) where there is no display link (every platform but macOS).
pub fn wake_display_links() -> usize {
    let links: Vec<_> = LINKS.lock().unwrap().iter().filter_map(|l| l.upgrade()).collect();
    for l in &links {
        l.wake();
    }
    links.len()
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

    /// A registered fake: `wake` is the present rule over its own `IdleLink`.
    struct Woken {
        l: IdleLink,
        f: Fake,
    }

    impl Wake for Woken {
        fn wake(&self) {
            self.l.present(&self.f);
        }
    }

    #[test]
    fn wake_display_links_starts_a_stopped_link_once_and_drops_dead_ones() {
        let a: Arc<Woken> = Arc::new(Woken { l: IdleLink::running(), f: Fake::new() });
        let gone: Arc<Woken> = Arc::new(Woken { l: IdleLink::running(), f: Fake::new() });
        let a_dyn: Arc<dyn Wake> = a.clone();
        let gone_dyn: Arc<dyn Wake> = gone.clone();
        register(Arc::downgrade(&a_dyn));
        register(Arc::downgrade(&gone_dyn));
        drop((gone_dyn, gone));
        for _ in 0..IDLE_STOP {
            a.l.vsync();
        }
        a.l.stop_if_idle(&a.f);
        assert!(!a.l.is_running());
        // Other tests may register links of their own in this process: count only ours.
        assert!(wake_display_links() >= 1);
        assert!(a.l.is_running());
        wake_display_links();
        assert_eq!((a.f.starts.load(Ordering::SeqCst), a.f.stops.load(Ordering::SeqCst)), (1, 1));
        // The count started again: it takes IDLE_STOP more vsyncs to ask for a stop.
        let asked: u32 = (0..IDLE_STOP - 1).map(|_| a.l.vsync() as u32).sum();
        assert_eq!(asked, 0);
        // The next register drops the dead link.
        let b_dyn: Arc<dyn Wake> = Arc::new(Woken { l: IdleLink::running(), f: Fake::new() });
        register(Arc::downgrade(&b_dyn));
        assert!(LINKS.lock().unwrap().iter().all(|l| l.strong_count() > 0));
    }
}

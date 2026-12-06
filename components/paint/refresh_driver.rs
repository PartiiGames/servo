/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, LazyCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};
use embedder_traits::{EventLoopWaker, RefreshDriver};
use log::warn;
use servo_constellation_traits::EmbedderToConstellationMessage;
use timers::{BoxedTimerCallback, TimerEventRequest, TimerScheduler};

use crate::painter::Painter;
use crate::webview_renderer::WebViewRenderer;

/// The [`BaseRefreshDriver`] is a "base class" for [`RefreshDriver`] trait
/// implementations. It encapsulates shared behavior so that it does not have to be
/// implemented by all trait implementations. It is responsible for providing
/// [`RefreshDriver`] implementations with a callback that is used to wake up the event
/// loop and trigger frame readiness.
pub(crate) struct BaseRefreshDriver {
    /// Whether or not the [`BaseRefreshDriver`] is waiting for a frame. Once the [`RefreshDriver`]
    /// informs the base that a frame start happened, this becomes false.
    waiting_for_frame: Arc<AtomicBool>,
    /// An [`EventLooperWaker`] which alerts the main UI event loop when a frame start occurs.
    event_loop_waker: Box<dyn EventLoopWaker>,
    /// A list of internal observers that watch for frame starts.
    observers: RefCell<Vec<Rc<dyn RefreshDriverObserver>>>,
    /// The implementation of the [`RefreshDriver`]. By default this is a simple timer, but the
    /// embedder can install a custom driver, such as one that is run via the hardware vsync signal.
    refresh_driver: Rc<dyn RefreshDriver>,
    /// Partii (PARTII_FRAME_TIMER=1): the timer of the current slot fired and
    /// its frame start has not been handed to the observers yet.
    slot_fired: Arc<AtomicBool>,
    /// Partii (PARTII_FRAME_TIMER): this slot's observers already ran from the timer (no paint was
    /// pending then), so the paint that follows in the same slot must not tick them again.
    ticked_without_paint: Cell<bool>,
}

/// Partii (off by default): `PARTII_FRAME_TIMER=1` makes the refresh timer the frame clock.
/// 1. Each timer slot is handed to the observers (the rAF tick to the constellation) when the timer
///    fires, even when nothing is ready to paint. Without it a frame start reaches the observers
///    only inside a paint (`notify_will_paint`), so a slot whose frame was not there yet sent no
///    tick and the page waited for its own fallback timer.
/// 2. On macOS, PaintTimerThread runs on the time-constraint (realtime) policy, as CoreVideo's
///    display link thread does: period one frame, 1 ms of compute, 2 ms constraint, preemptible,
///    so it can never starve the game. Ordinary threads' timed waits can wake far past their
///    deadline when macOS coalesces timers (the headless player under macq: 15 ms waits woke
///    ~85 ms late); a realtime thread's do not.
/// Mac M5, ecs headless (macq 2337-2338): 11-13 fps without, 59.5-59.8 fps with (frame p95 17 ms;
/// WebKit proxy 60 fps, p95 18 ms). Neither half alone helped.
fn frame_timer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PARTII_FRAME_TIMER").as_deref() == Ok("1"))
}

/// The in-flight guard of `maybe_tick_without_paint`, on with `PARTII_FRAME_TIMER`;
/// `PARTII_FRAME_TIMER_GUARD=0` turns it off (A/B against the unguarded tick).
fn frame_timer_guard() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PARTII_FRAME_TIMER_GUARD").as_deref() != Ok("0"))
}

/// The realtime policy for PaintTimerThread (see `frame_timer`). A refusal is logged and the thread
/// keeps its normal policy.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn set_paint_timer_realtime(period: Duration) {
    #[repr(C)]
    struct TimeConstraint {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_thread_self() -> u32;
        fn mach_port_deallocate(task: u32, name: u32) -> i32;
        fn mach_task_self() -> u32;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn thread_policy_set(thread: u32, flavor: i32, info: *mut i32, count: u32) -> i32;
    }
    const THREAD_TIME_CONSTRAINT_POLICY: i32 = 2;
    // SAFETY: mach calls on this thread's own port with a correctly sized, initialised struct; the
    // port reference mach_thread_self adds is released after use.
    unsafe {
        let mut tb = Timebase::default();
        mach_timebase_info(&mut tb);
        let ticks = |d: Duration| -> u32 {
            ((d.as_nanos() as u64).saturating_mul(tb.denom.max(1) as u64) / tb.numer.max(1) as u64)
                .min(u32::MAX as u64) as u32
        };
        let thread = mach_thread_self();
        let mut policy = TimeConstraint {
            period: ticks(period),
            computation: ticks(Duration::from_micros(1000)),
            constraint: ticks(Duration::from_micros(2000)),
            preemptible: 1,
        };
        let rc = thread_policy_set(
            thread,
            THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy as *mut TimeConstraint as *mut i32,
            4,
        );
        mach_port_deallocate(mach_task_self(), thread);
        if rc != 0 {
            log::warn!("PaintTimerThread: realtime policy refused (thread_policy_set {rc})");
        }
    }
}

impl BaseRefreshDriver {
    pub(crate) fn new(
        event_loop_waker: Box<dyn EventLoopWaker>,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
        timer_refresh_driver: &LazyCell<Rc<TimerRefreshDriver>>,
    ) -> Self {
        let refresh_driver = refresh_driver.unwrap_or_else(|| (**timer_refresh_driver).clone());
        Self {
            waiting_for_frame: Arc::new(AtomicBool::new(false)),
            event_loop_waker,
            observers: Default::default(),
            refresh_driver,
            slot_fired: Arc::new(AtomicBool::new(false)),
            ticked_without_paint: Cell::new(false),
        }
    }

    pub(crate) fn add_observer(&self, observer: Rc<dyn RefreshDriverObserver>) {
        let mut observers = self.observers.borrow_mut();
        observers.push(observer);

        // If this is the first observer, make sure to observe the next frame.
        if observers.len() == 1 {
            self.observe_next_frame();
        }
    }

    pub(crate) fn notify_will_paint(&self, painter: &mut Painter) {
        // Partii (PARTII_FRAME_TIMER): this slot already ticked from the timer; the paint is that
        // slot's frame, and the next tick waits for the next slot (armed then).
        if frame_timer() && self.ticked_without_paint.replace(false) && !self.slot_fired.load(Ordering::Relaxed) {
            return;
        }
        self.slot_fired.store(false, Ordering::Relaxed);
        self.tick_observers(painter);
    }

    /// Partii (PARTII_FRAME_TIMER=1): called on the main thread after each turn of
    /// the painter's updates. When this slot's timer has fired, observers are waiting for it and no
    /// repaint is pending (so no paint would carry the frame start), tick the observers now.
    pub(crate) fn maybe_tick_without_paint(&self, painter: &mut Painter, repaint_pending: bool) {
        if !frame_timer() || repaint_pending || self.observers.borrow().is_empty() {
            return;
        }
        // Guard: while a frame is still in flight (sent to WebRender and not ready, held by the
        // FrameDelayer, or deferred by the frames-in-flight limit), a new frame start would only
        // queue behind it. A render-bound page (Linux llvmpipe, blur 1280x720: render 18-33 ms)
        // then reached 60 fps on average but stalled 84-121 ms every round (hatlab 940dbcb1).
        // The slot stays fired, so the paint of the in-flight frame ticks the observers.
        if frame_timer_guard() && painter.has_pending_frames() {
            return;
        }
        if !self.slot_fired.swap(false, Ordering::Relaxed) {
            return;
        }
        self.ticked_without_paint.set(true);
        self.tick_observers(painter);
    }

    fn tick_observers(&self, painter: &mut Painter) {
        // Limit the borrow of `self.observers` to the minimum here.
        let still_has_observers = {
            let mut observers = self.observers.borrow_mut();
            observers.retain(|observer| observer.frame_started(painter));
            !observers.is_empty()
        };

        if still_has_observers {
            self.observe_next_frame();
        }
    }

    fn observe_next_frame(&self) {
        self.waiting_for_frame.store(true, Ordering::Relaxed);

        let waiting_for_frame = self.waiting_for_frame.clone();
        let slot_fired = self.slot_fired.clone();
        let event_loop_waker = self.event_loop_waker.clone_box();
        self.refresh_driver.observe_next_frame(Box::new(move || {
            waiting_for_frame.store(false, Ordering::Relaxed);
            slot_fired.store(true, Ordering::Relaxed);
            event_loop_waker.wake();
        }));
    }

    /// Whether or not the renderer should trigger a message to the embedder to request a
    /// repaint. This might be true if we are animating and we are still waiting for a new
    /// frame from the `RefreshDriver`.
    pub(crate) fn wait_to_paint(&self) -> bool {
        !self.observers.borrow().is_empty() && self.waiting_for_frame.load(Ordering::Relaxed)
    }
}

/// A [`RefreshDriverObserver`] is an internal subscriber to frame start signals from the
/// [`RefreshDriver`]. Examples of these kind of observers would be one that triggers new
/// animation frames right after vsync signals or one that handles touch interactions once
/// per frame.
pub(crate) trait RefreshDriverObserver {
    /// Informs the observer that a new frame has started. The observer should return
    /// `true` to keep observing or `false` if wants to stop observing and should be
    /// removed by the [`BaseRefreshDriver`].
    fn frame_started(&self, painter: &mut Painter) -> bool;
}

/// The [`AnimationRefreshDriverObserver`] is the default implementation of a
/// [`RefreshDriver`] on systems without vsync hardware integration. It has a very basic
/// way of triggering frames using a timer. It prevents new animation frames until the
/// timer has fired.
pub(crate) struct AnimationRefreshDriverObserver {
    /// The channel on which messages can be sent to the Constellation.
    pub(crate) constellation_sender: Sender<EmbedderToConstellationMessage>,

    /// Whether or not we are currently animating via a timer.
    pub(crate) animating: Cell<bool>,
}

impl AnimationRefreshDriverObserver {
    pub(crate) fn new(constellation_sender: Sender<EmbedderToConstellationMessage>) -> Self {
        Self {
            constellation_sender,
            animating: Default::default(),
        }
    }

    pub(crate) fn notify_animation_state_changed(
        &self,
        webview_renderer: &WebViewRenderer,
    ) -> bool {
        if !webview_renderer.animating() {
            // If no other WebView is animating we will officially stop animating once the
            // next frame has been painted.
            return false;
        }

        if let Err(error) = send_tick(
            &self.constellation_sender,
            EmbedderToConstellationMessage::TickAnimation(vec![webview_renderer.id]),
        ) {
            warn!("Sending tick to constellation failed ({error:?}).");
        }

        if self.animating.get() {
            return false;
        }

        self.animating.set(true);
        true
    }
}

impl RefreshDriverObserver for AnimationRefreshDriverObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        // If any WebViews are animating ask them to paint again for another animation tick.
        let animating_webviews = painter.animating_webviews();

        // If nothing is animating any longer, update our state and exit early without requesting
        // any new frames.
        if animating_webviews.is_empty() {
            self.animating.set(false);
            return false;
        }

        // Request new animation frames from all animating WebViews.
        if let Err(error) = send_tick(
            &self.constellation_sender,
            EmbedderToConstellationMessage::TickAnimation(animating_webviews),
        ) {
            warn!("Sending tick to constellation failed ({error:?}).");
            return false;
        }

        self.animating.set(true);
        true
    }
}

/// Partii (perf 12-06, TEST ONLY, inert unless the variable below is set): every animation tick
/// reaches the constellation after a random delay of 0..J ms (uniform, fixed seed), as a tick a
/// late paint carries would. Used to prove the rAF guard's behaviour under tick lateness on a
/// headless node (harness/perf/raf-jitter-gate.txt). Set by
/// `PARTII_TESTONLY_TICK_JITTER_MS_NEVER_IN_GAMES=<J>` (1..50); the name says it must never be set
/// for a game, and the player prints a warning on stderr when it is. Ticks keep their order (one
/// FIFO thread; each waits for its own deadline).
fn tick_jitter_ms() -> u64 {
    static J: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *J.get_or_init(|| {
        let j = std::env::var("PARTII_TESTONLY_TICK_JITTER_MS_NEVER_IN_GAMES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|j| (1..=50).contains(j))
            .unwrap_or(0);
        if j > 0 {
            eprintln!("WARNING: PARTII_TESTONLY_TICK_JITTER_MS_NEVER_IN_GAMES={j}: animation ticks are delayed 0-{j} ms on purpose (test only)");
        }
        j
    })
}

type JitterItem = (Instant, Sender<EmbedderToConstellationMessage>, EmbedderToConstellationMessage);

fn send_tick(
    sender: &Sender<EmbedderToConstellationMessage>,
    message: EmbedderToConstellationMessage,
) -> Result<(), crossbeam_channel::SendError<EmbedderToConstellationMessage>> {
    let j = tick_jitter_ms();
    if j == 0 {
        return sender.send(message);
    }
    static QUEUE: std::sync::OnceLock<Sender<JitterItem>> = std::sync::OnceLock::new();
    static SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x9e3779b97f4a7c15);
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded::<JitterItem>();
        let _ = thread::Builder::new()
            .name(String::from("TickJitterTestOnly"))
            .spawn(move || {
                while let Ok((at, to, msg)) = rx.recv() {
                    let now = Instant::now();
                    if at > now {
                        thread::sleep(at - now);
                    }
                    if to.send(msg).is_err() {
                        return;
                    }
                }
            });
        tx
    });
    // xorshift64: a fixed sequence per process, so arms see the same delay pattern.
    let mut x = SEED.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    SEED.store(x, Ordering::Relaxed);
    let delay = Duration::from_micros(x % (j * 1000 + 1));
    if let Err(e) = queue.send((Instant::now() + delay, sender.clone(), message)) {
        let (_, _, message) = e.into_inner();
        return sender.send(message);
    }
    Ok(())
}

enum TimerThreadMessage {
    Request(TimerEventRequest),
    Quit,
}

/// A thread that manages a [`TimerScheduler`] running in the background of the
/// [`RefreshDriver`]. This is necessary because we need a reliable way of waking up the
/// embedder's main thread, which may just be sleeping until the `EventLoopWaker` asks it
/// to wake up.
///
/// It would be nice to integrate this somehow into the embedder thread, but it would
/// require both some communication with the embedder and for all embedders to be well
/// behave respecting wakeup timeouts -- a bit too much to ask at the moment.
pub(crate) struct TimerRefreshDriver {
    sender: Sender<TimerThreadMessage>,
    join_handle: Option<JoinHandle<()>>,
    /// Partii: the start time of the latest frame asked for. The next frame starts one period
    /// after it (or at once, if that time has passed), so frames sit on a fixed grid instead of
    /// starting a fixed delay after the previous paint began (upstream: 1/120 s after each
    /// request, so a frame took its work time plus 8.3 ms, and an idle page ran at ~110 Hz).
    next_frame_start: Cell<Option<Instant>>,
}

impl Default for TimerRefreshDriver {
    fn default() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded::<TimerThreadMessage>();
        let join_handle = thread::Builder::new()
            .name(String::from("PaintTimerThread"))
            .spawn(move || {
                #[cfg(target_os = "macos")]
                if frame_timer() {
                    set_paint_timer_realtime(frame_period());
                }
                let mut scheduler = TimerScheduler::default();

                loop {
                    let recv_result = match scheduler.next_deadline() {
                        Some(deadline) => receiver.recv_deadline(deadline),
                        None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match recv_result {
                        Ok(TimerThreadMessage::Request(request)) => {
                            scheduler.schedule_timer(request);
                        },
                        Err(RecvTimeoutError::Timeout) => scheduler.dispatch_completed_timers(),
                        Ok(TimerThreadMessage::Quit) | Err(RecvTimeoutError::Disconnected) => {
                            return;
                        },
                    }
                }
            })
            .expect("Could not create RefreshDriver timer thread.");

        Self {
            sender,
            join_handle: Some(join_handle),
            next_frame_start: Cell::new(None),
        }
    }
}

/// Partii (perf, experiment, off by default): PARTII_REFRESH_GRID=1 keeps the frame grid at a
/// late request. It brought worker-canvas pages from 59.6 to 60 Hz, but GPU-bound pages then got
/// their next frame sooner after a slow one and did worse (3d p95 20.5 -> 34.7 ms, rocket-to-heaven
/// 59.2 -> 58.8 fps, corpus job 4a7083e7), so the old restart stays the default.
fn keep_grid() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PARTII_REFRESH_GRID").as_deref() == Ok("1"))
}

/// Partii: one frame at `shell_refresh_rate_hz` (default 60).
pub(crate) fn frame_period() -> Duration {
    let hz = servo_config::pref!(shell_refresh_rate_hz).clamp(1, 1000);
    Duration::from_nanos(1_000_000_000 / hz as u64)
}

impl TimerRefreshDriver {
    pub(crate) fn queue_timer(&self, duration: Duration, callback: BoxedTimerCallback) {
        let _ = self
            .sender
            .send(TimerThreadMessage::Request(TimerEventRequest {
                callback,
                duration,
            }));
    }
}

impl RefreshDriver for TimerRefreshDriver {
    fn observe_next_frame(&self, new_start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        let now = Instant::now();
        let period = frame_period();
        let start = match self.next_frame_start.get() {
            // A frame is already due: this request joins it.
            Some(start) if start > now => start,
            // Partii (perf): the next slot on the grid, kept on the grid even when this request
            // comes a little late (it then starts at once). Restarting the grid at `now` made a
            // page whose request arrives just after its slot (a worker canvas's page: the
            // request follows the painter's frame) run at ~59.6 Hz instead of 60. Whole missed
            // periods are skipped, so a long frame never makes a burst of catch-up frames.
            Some(start) if !keep_grid() => (start + period).max(now),
            Some(start) => {
                let mut next = start + period;
                while next + period <= now {
                    next += period;
                }
                next
            },
            None => now,
        };
        self.next_frame_start.set(Some(start));
        self.queue_timer(
            start.saturating_duration_since(now),
            new_start_frame_callback,
        );
    }
}

impl Drop for TimerRefreshDriver {
    fn drop(&mut self) {
        let _ = self.sender.send(TimerThreadMessage::Quit);
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

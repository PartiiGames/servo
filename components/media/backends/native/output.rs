/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The process-wide audio output: one cpal stream (or a timer-driven null output when there is no
//! device), mixing every registered source. Web Audio sinks and `<audio>` players are sources.
//!
//! Without a device, or after the device's stream fails, the null output runs and the device is
//! retried every 2 s, backing off to a minute. `PARTII_AUDIO=null` forces the null output;
//! `PARTII_AUDIO_RATE` sets its rate (default 48000). The null output pulls from every source in
//! real time, so render threads and players run (and AnalyserNodes see real samples) on machines
//! without a sound card.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

/// Something the output mixes in. `mix` adds `out.len() / channels` frames of interleaved audio
/// at `rate` into `out`, which may already hold other sources' audio.
pub trait OutputSource: Send + Sync {
    fn mix(&self, out: &mut [f32], channels: usize, rate: u32);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutputKind {
    Device,
    Null,
}

pub struct Output {
    sources: Mutex<Vec<Weak<dyn OutputSource>>>,
    format: Mutex<(u32, usize, OutputKind)>,
    /// Frames per output callback (the device's period), last seen; 0 before the first one.
    period: AtomicUsize,
    /// Partii: when a rendered buffer last held sound (ms on `clock()`), for the background pause.
    last_sound_ms: AtomicU64,
    /// Partii: sound rendered while the device was closed in the background, played first when it reopens.
    pending: Mutex<VecDeque<f32>>,
}

/// Partii: every window of the app is out of sight (the embedder says so: `set_background`). While it is and the output
/// has been silent for `BACKGROUND_SILENT`, the device stream is closed (no device callbacks, no sound server thread);
/// the sources are still rendered in time every `BACKGROUND_POLL`, and the first sound (or the app coming back) opens
/// the device again with that sound queued first. Audible sound is never cut.
static BACKGROUND: AtomicBool = AtomicBool::new(false);
const BACKGROUND_SILENT: Duration = Duration::from_secs(5);
const BACKGROUND_POLL: Duration = Duration::from_millis(250);

/// Partii: the app is out of sight (`true`) or back.
pub fn set_background(background: bool) {
    BACKGROUND.store(background, Ordering::SeqCst);
}

fn clock() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

static OUTPUT: OnceLock<Arc<Output>> = OnceLock::new();

const NULL_DEFAULT_RATE: u32 = 48000;
const NULL_PERIOD: Duration = Duration::from_millis(10);
const DEVICE_RETRY_MIN: Duration = Duration::from_secs(2);
const DEVICE_RETRY_MAX: Duration = Duration::from_secs(60);

pub fn output() -> Arc<Output> {
    OUTPUT.get_or_init(Output::start).clone()
}

impl Output {
    /// The output's current (rate, channels, kind).
    pub fn format(&self) -> (u32, usize, OutputKind) {
        *self.format.lock().unwrap()
    }

    /// Start mixing `source` in. The output holds only a weak reference: dropping the last
    /// strong reference removes the source.
    pub fn add_source(&self, source: Weak<dyn OutputSource>) {
        self.sources.lock().unwrap().push(source);
    }

    /// Seconds of audio one output callback covers (10 ms until the first callback).
    pub fn period_secs(&self) -> f64 {
        let (rate, _, _) = self.format();
        match self.period.load(Ordering::Relaxed) {
            0 => 0.01,
            frames => frames as f64 / rate.max(1) as f64,
        }
    }

    /// Partii: how long the output has rendered only silence.
    fn silent_for(&self) -> Duration {
        Duration::from_millis(clock().saturating_sub(self.last_sound_ms.load(Ordering::Relaxed)))
    }

    pub(crate) fn render(&self, out: &mut [f32], channels: usize, rate: u32) {
        let frames = out.len() / channels.max(1);
        let before = self.period.swap(frames, Ordering::Relaxed);
        // Partii (audio-start, 12-30): PARTII_AUDIO_LOG=1 names the output's callback size whenever it changes, and
        // the time between callbacks: one callback's span is how long a play() can wait for its first frames.
        if before != frames && std::env::var("PARTII_AUDIO_LOG").is_ok_and(|v| v == "1") {
            eprintln!(
                "partii-audio: output callback {frames} frames at {rate} Hz ({:.1} ms), {:?}, {} ms after start",
                frames as f64 * 1000. / rate.max(1) as f64,
                self.format().2,
                clock(),
            );
        }
        // Sound rendered while the device was closed in the background goes first (the device just reopened).
        let queued = {
            let mut pending = self.pending.lock().unwrap();
            let n = pending.len().min(out.len());
            for (o, s) in out.iter_mut().zip(pending.drain(..n)) {
                *o = s;
            }
            n
        };
        let out_all = out;
        let out = &mut out_all[queued..];
        out.iter_mut().for_each(|s| *s = 0.);
        let sources: Vec<Arc<dyn OutputSource>> = {
            let mut sources = self.sources.lock().unwrap();
            sources.retain(|s| s.strong_count() > 0);
            sources.iter().filter_map(|s| s.upgrade()).collect()
        };
        for source in sources {
            source.mix(out, channels, rate);
        }
        for s in out.iter_mut() {
            *s = s.clamp(-1., 1.);
        }
        if queued > 0 || out.iter().any(|s| s.abs() > 1e-5) {
            self.last_sound_ms.store(clock(), Ordering::Relaxed);
        }
        // The far end for the microphones' echo cancellation (nothing to do when none is open).
        crate::aec::feed_render(out_all, channels, rate);
    }

    /// Partii: the device stream is closed in the background: render the sources in time every BACKGROUND_POLL
    /// (they stay in step, as the null output does) until one sounds or the app is back; keep that sound for the
    /// device.
    fn background_until_sound(&self, rate: u32, channels: usize) {
        let max_frames = (rate as usize) / 5;
        let mut buf = vec![0f32; max_frames * channels];
        let start = Instant::now();
        let mut frames_done: u64 = 0;
        loop {
            thread::sleep(BACKGROUND_POLL);
            let due = (start.elapsed().as_secs_f64() * rate as f64) as u64;
            if due > frames_done + max_frames as u64 {
                frames_done = due - max_frames as u64;
            }
            let frames = (due - frames_done) as usize;
            frames_done += frames as u64;
            let out = &mut buf[..frames * channels];
            self.render(out, channels, rate);
            let sound = out.iter().any(|s| s.abs() > 1e-5);
            if sound || !BACKGROUND.load(Ordering::SeqCst) {
                if sound {
                    self.pending.lock().unwrap().extend(out.iter().copied());
                }
                return;
            }
        }
    }

    fn start() -> Arc<Output> {
        let output = Arc::new(Output {
            sources: Mutex::new(Vec::new()),
            period: AtomicUsize::new(0),
            format: Mutex::new((NULL_DEFAULT_RATE, 2, OutputKind::Null)),
            last_sound_ms: AtomicU64::new(clock()),
            pending: Mutex::new(VecDeque::new()),
        });
        let force_null = std::env::var("PARTII_AUDIO")
            .map(|v| v.eq_ignore_ascii_case("null") || v == "0" || v.eq_ignore_ascii_case("off"))
            .unwrap_or(false);
        let (ready_tx, ready_rx) = mpsc::channel();
        let output_ = output.clone();
        thread::Builder::new()
            .name("PartiiAudioOutput".to_owned())
            .spawn(move || {
                if force_null {
                    run_null(&output_, &ready_tx, None);
                    return;
                }
                // Use the device while it works. Without one (or after its stream fails) run the
                // null output and look for a device again now and then, backing off to a minute.
                let mut retry = DEVICE_RETRY_MIN;
                let mut attempts = 0u32;
                loop {
                    attempts += 1;
                    let (err_tx, err_rx) = mpsc::channel();
                    match crate::device::open(output_.clone(), err_tx) {
                        Ok((stream, rate, channels)) => {
                            *output_.format.lock().unwrap() = (rate, channels, OutputKind::Device);
                            info!("audio output: device, {rate} Hz, {channels} ch");
                            let _ = ready_tx.send(());
                            retry = DEVICE_RETRY_MIN;
                            // Keep the stream alive on this thread (cpal streams aren't Send on
                            // every platform) until it reports an error, or (Partii) the app is in the
                            // background and silent: then it closes until there is sound again.
                            let error = loop {
                                match err_rx.recv_timeout(Duration::from_millis(500)) {
                                    Ok(e) => break Some(e),
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break Some("disconnected".to_owned()),
                                    Err(mpsc::RecvTimeoutError::Timeout) => {
                                        if BACKGROUND.load(Ordering::SeqCst) && output_.silent_for() >= BACKGROUND_SILENT {
                                            break None;
                                        }
                                    },
                                }
                            };
                            drop(stream);
                            match error {
                                Some(error) => warn!("audio output: device stream failed ({error}); reopening"),
                                None => {
                                    info!("audio output: closed (background, silent); reopens on sound or when back");
                                    output_.background_until_sound(rate, channels);
                                    info!("audio output: reopening (sound or back)");
                                },
                            }
                            continue;
                        },
                        Err(error) if attempts == 1 => {
                            info!(
                                "audio output: no usable device ({error}); using the null output"
                            );
                        },
                        Err(error) => debug!("audio output: still no usable device ({error})"),
                    }
                    run_null(&output_, &ready_tx, Some(retry));
                    retry = (retry * 2).min(DEVICE_RETRY_MAX);
                }
            })
            .expect("Failed to spawn the audio output thread");
        let _ = ready_rx.recv_timeout(Duration::from_secs(5));
        output
    }
}

fn null_rate() -> u32 {
    std::env::var("PARTII_AUDIO_RATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|r| (8000..=384000).contains(r))
        .unwrap_or(NULL_DEFAULT_RATE)
}

/// The null output: pull every source in real time and drop the samples, for `run_for` (or
/// for ever).
fn run_null(output: &Output, ready: &mpsc::Sender<()>, run_for: Option<Duration>) {
    let rate = null_rate();
    let channels = 2;
    *output.format.lock().unwrap() = (rate, channels, OutputKind::Null);
    let _ = ready.send(());
    let max_frames = (rate as usize) / 10;
    let mut buf = vec![0f32; max_frames * channels];
    let start = Instant::now();
    let mut frames_done: u64 = 0;
    while run_for.is_none_or(|d| start.elapsed() < d) {
        let due = (start.elapsed().as_secs_f64() * rate as f64) as u64;
        // Never try to catch up more than 100 ms after a stall.
        if due > frames_done + max_frames as u64 {
            frames_done = due - max_frames as u64;
        }
        let frames = (due - frames_done) as usize;
        if frames > 0 {
            let out = &mut buf[..frames * channels];
            output.render(out, channels, rate);
            frames_done += frames as u64;
        }
        thread::sleep(NULL_PERIOD);
    }
}

/// The rate a default AudioContext gets on an output running at `output_rate`: that rate, or
/// 48000 when AudioContext can't use it (outside 8000..=192000).
pub fn context_rate(output_rate: u32) -> u32 {
    if (8000..=192000).contains(&output_rate) {
        output_rate
    } else {
        48000
    }
}

/// Write one stereo frame into an interleaved output frame of `channels` channels.
#[inline]
pub fn add_stereo(frame: &mut [f32], l: f32, r: f32) {
    match frame.len() {
        0 => {},
        1 => frame[0] += 0.5 * (l + r),
        _ => {
            frame[0] += l;
            frame[1] += r;
        },
    }
}

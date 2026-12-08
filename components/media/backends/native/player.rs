/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `<audio>`/`<video>` player: buffers the fetched bytes, decodes the audio with symphonia on
//! its own thread a little ahead of playback, and plays it through the shared output. With the
//! video features, a WebM's video track is decoded on the same thread (webm/mod.rs) and its pictures
//! go to the element's renderer when the clock reaches them: the audio clock, or the wall clock
//! when there is no audio (or it has ended). Files with neither report an error.

use std::collections::HashMap;
#[cfg(feature = "video")]
use std::collections::VecDeque;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicU64, Ordering};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_media::MediaInstanceError;
use servo_media_player::audio::AudioRenderer;
use servo_media_player::metadata::Metadata;
use servo_media_player::video::VideoFrameRenderer;
#[cfg(feature = "video")]
use servo_media_player::video::{Buffer, VideoFrame, VideoFrameData};
use servo_media_player::{PlaybackState, Player, PlayerError, PlayerEvent};
use servo_media_streams::registry::MediaStreamId;
use servo_media_traits::MediaInstance;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::output::{OutputSource, add_stereo, context_rate, output};
use crate::queue::FrameQueue;

/// Decode ahead of playback by this much (seconds) while playing.
const LOW_WATER_SECS: f64 = 0.5;
const HIGH_WATER_SECS: f64 = 1.0;
/// A player that is not playing (never started, paused, rewound after its end) keeps only this much decoded: enough
/// to start at once, refilled to HIGH_WATER_SECS on the hub's step right after `play` (gamemem 12-08: a sound pool of
/// 46 players each kept 1 s decoded plus a 1 s scratch).
const PREROLL_SECS: f64 = 0.25;
/// The most `NativePlayer` reserves ahead from the announced input size (a bogus Content-Length must not allocate GBs).
const MAX_RESERVE: u64 = 256 << 20;
const POSITION_INTERVAL: Duration = Duration::from_millis(100);
const TICK: Duration = Duration::from_millis(15);
/// Decoded pictures kept ahead of the clock.
#[cfg(feature = "video")]
const VIDEO_AHEAD: usize = 4;

/// Live counters for the players' memory and underruns (gamemem stream, 2026-12-08), logged to the file named by
/// `PARTII_AUDIO_PLAYER_LOG` (appended; one line at most every LOG_EVERY while a hub player plays, and one when a player
/// is dropped). Compressed bytes still being fetched (`NativePlayer::data`) are counted here; the hub adds what its
/// players hold (the open file, FIFO and scratch capacity) when it writes a line.
pub(crate) mod stats {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    pub(crate) const LOG_EVERY: Duration = Duration::from_secs(5);
    /// Capacity of every `NativePlayer::data` (the fetched bytes before the player opens them).
    pub(crate) static PENDING_BYTES: AtomicI64 = AtomicI64::new(0);
    pub(crate) static UNDERRUNS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static UNDERRUN_FRAMES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static ERRORS: AtomicU64 = AtomicU64::new(0);

    /// What one hub player holds.
    #[derive(Default, Clone, Copy)]
    pub(crate) struct Held {
        pub(crate) open_bytes: usize,
        pub(crate) fifo_bytes: usize,
        pub(crate) scratch_bytes: usize,
        pub(crate) playing: bool,
    }

    pub(crate) fn pending(old_cap: usize, new_cap: usize) {
        PENDING_BYTES.fetch_add(new_cap as i64 - old_cap as i64, Relaxed);
    }

    struct Log {
        file: File,
        start: Instant,
        last: Option<Instant>,
    }

    fn log() -> Option<&'static Mutex<Log>> {
        static LOG: OnceLock<Option<Mutex<Log>>> = OnceLock::new();
        LOG.get_or_init(|| {
            let path = std::env::var_os("PARTII_AUDIO_PLAYER_LOG")?;
            let file = OpenOptions::new().create(true).append(true).open(path).ok()?;
            Some(Mutex::new(Log { file, start: Instant::now(), last: None }))
        })
        .as_ref()
    }

    pub(crate) fn enabled() -> bool {
        log().is_some()
    }

    /// Writes a line if `force` or LOG_EVERY has passed since the last one.
    pub(crate) fn write(force: bool, players: &[Held]) {
        let Some(log) = log() else { return };
        let mut log = log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if !force && log.last.is_some_and(|t| now.duration_since(t) < LOG_EVERY) {
            return;
        }
        log.last = Some(now);
        let sum = |f: fn(&Held) -> usize| players.iter().map(f).sum::<usize>();
        let exe = std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        let line = format!(
            "partii-audio-player pid={} exe={} t={:.1} players={} playing={} pending={} open={} fifo={} scratch={} underruns={} underrun_frames={} errors={}\n",
            std::process::id(),
            exe,
            now.duration_since(log.start).as_secs_f64(),
            players.len(),
            players.iter().filter(|h| h.playing).count(),
            PENDING_BYTES.load(Relaxed),
            sum(|h| h.open_bytes),
            sum(|h| h.fifo_bytes),
            sum(|h| h.scratch_bytes),
            UNDERRUNS.load(Relaxed),
            UNDERRUN_FRAMES.load(Relaxed),
            ERRORS.load(Relaxed),
        );
        let _ = log.file.write_all(line.as_bytes());
    }
}

struct PlayState {
    fifo: FrameQueue,
    src_rate: u32,
    playing: bool,
    suspended: bool,
    volume: f32,
    muted: bool,
    context_muted: bool,
    playback_rate: f64,
    /// Seconds at the start of the FIFO's timeline (set by seeks).
    base_time: f64,
    /// Frames played since `base_time`.
    consumed: u64,
    /// The media's duration once known (the whole file is in memory, so all of it is buffered).
    duration: Option<f64>,
    /// The decoder has reached the end and the FIFO has its tail: a short read is the end, not an underrun.
    at_end: bool,
    /// Output callbacks that got fewer frames than they asked for while playing, and the frames missing.
    underruns: u64,
    underrun_frames: u64,
}

impl PlayState {
    fn new() -> Self {
        Self {
            fifo: FrameQueue::new(),
            src_rate: 0,
            playing: false,
            suspended: false,
            volume: 1.,
            muted: false,
            context_muted: false,
            playback_rate: 1.,
            base_time: 0.,
            consumed: 0,
            duration: None,
            at_end: false,
            underruns: 0,
            underrun_frames: 0,
        }
    }

    fn position(&self) -> f64 {
        if self.src_rate == 0 {
            return self.base_time;
        }
        self.base_time + self.consumed as f64 / self.src_rate as f64
    }
}

// MediaElementAudioSourceNode renders at the context's rate, which the player isn't told: it uses
// the default context rate for this output (`output::context_rate`). A page that picks another
// sampleRate gets its element audio at the wrong speed.

pub(crate) struct PlayerShared {
    state: Mutex<PlayState>,
    /// Set for `createMediaElementSource`: the audio goes to the Web Audio graph, not the output.
    renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
    /// Fractional renderer frames carried between output callbacks.
    renderer_carry: Mutex<f64>,
}

impl PlayerShared {
    /// The play state, also after a hub player panicked while holding it (the hub stops that
    /// player; its element and the output must not panic on the poisoned lock).
    fn st(&self) -> MutexGuard<'_, PlayState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Pull `frames` frames at `rate` from the FIFO (resampled), calling `put` per frame.
    fn pull(st: &mut PlayState, frames: usize, rate: u32, mut put: impl FnMut(usize, f32, f32)) {
        let gain = if st.muted || st.context_muted {
            0.
        } else {
            st.volume
        };
        let step = st.src_rate as f64 * st.playback_rate / rate as f64;
        let mut got = 0;
        st.consumed += st.fifo.read(frames, step, |i, l, r| {
            got += 1;
            put(i, l * gain, r * gain)
        });
        Self::count_underrun(st, frames, got);
    }

    /// A short read while playing, before the end of the stream, is an audible gap.
    fn count_underrun(st: &mut PlayState, asked: usize, got: usize) {
        if got < asked && !st.at_end {
            let missing = (asked - got) as u64;
            st.underruns += 1;
            st.underrun_frames += missing;
            stats::UNDERRUNS.fetch_add(1, Ordering::Relaxed);
            stats::UNDERRUN_FRAMES.fetch_add(missing, Ordering::Relaxed);
        }
    }
}

impl OutputSource for PlayerShared {
    fn mix(&self, out: &mut [f32], channels: usize, rate: u32) {
        let mut guard = self.st();
        let st = &mut *guard;
        if !st.playing || st.suspended || st.src_rate == 0 || st.playback_rate <= 0. {
            return;
        }
        let frames_out = out.len() / channels;
        match self.renderer {
            None => Self::pull(st, frames_out, rate, |i, l, r| {
                add_stereo(&mut out[i * channels..(i + 1) * channels], l, r)
            }),
            Some(ref renderer) => {
                // The output's callbacks are the clock: render the same span of time at the
                // renderer's rate.
                let renderer_rate = context_rate(rate);
                let mut carry = self.renderer_carry.lock().unwrap_or_else(PoisonError::into_inner);
                let exact = frames_out as f64 * renderer_rate as f64 / rate as f64 + *carry;
                let frames = exact.floor() as usize;
                *carry = exact - frames as f64;
                let mut left = vec![0f32; frames];
                let mut right = vec![0f32; frames];
                Self::pull(st, frames, renderer_rate, |i, l, r| {
                    left[i] = l;
                    right[i] = r;
                });
                drop(guard);
                let mut renderer = renderer.lock().unwrap();
                renderer.render(Box::new(left), 1);
                renderer.render(Box::new(right), 2);
            },
        }
    }
}

enum Cmd {
    Open(Arc<Vec<u8>>),
    Play,
    Pause,
    Seek(f64),
    Quit,
}

/// Where a player's commands go. Audio-only players (every `<audio>`, `new Audio()`) share one hub
/// thread, `PartiiAudioHub`: a game that keeps a pool of sound elements (hexii: 9 effects x 5 plus
/// its music) used to get one thread each, every one waking every TICK even while paused (perf job
/// 7613cecf: 50 PartiiAudioPlay threads, 32-63 ms/s CPU, up to 301 ms/s waiting to run). The hub
/// ticks only while one of its players is playing, and sleeps on its channel otherwise. A `<video>`
/// player (one with a video renderer) keeps its own thread, so picture decoding never delays audio.
enum Route {
    Own(Sender<Cmd>),
    Hub(Sender<HubMsg>, u64),
}

enum HubMsg<P = PlayerThread> {
    Add(u64, Box<P>),
    Cmd(u64, Cmd),
    /// Something outside the commands changed whether a player needs ticks (resume).
    Wake,
}

/// What the hub drives. One player's panic must not stop every sound: every call into a player is
/// caught, the player that panicked is dropped (after `failed`, which tells its element) and the
/// hub goes on with the others. Only in unwinding builds (dev-fast, release-fast): the shipping
/// profile is panic = "abort", where any panic ends the process.
trait HubPlayer {
    fn start(&mut self);
    fn handle(&mut self, cmd: Cmd);
    fn needs_tick(&self) -> bool;
    /// What each player's own loop did after every command and every tick (cheap when paused).
    fn step(&mut self);
    /// After a panic in one of the calls above: stop its sound and report the error.
    fn failed(&mut self, what: String);
    /// What it holds, for PARTII_AUDIO_PLAYER_LOG.
    fn held(&self) -> stats::Held {
        stats::Held::default()
    }
}

impl HubPlayer for PlayerThread {
    fn start(&mut self) {
        PlayerThread::start(self)
    }
    fn handle(&mut self, cmd: Cmd) {
        PlayerThread::handle(self, cmd)
    }
    fn needs_tick(&self) -> bool {
        PlayerThread::needs_tick(self)
    }
    fn step(&mut self) {
        self.fill();
        self.report();
    }
    fn held(&self) -> stats::Held {
        let st = self.shared.st();
        stats::Held {
            open_bytes: self.stream.as_ref().map_or(0, |s| s.bytes.len()),
            fifo_bytes: st.fifo.capacity_bytes(),
            scratch_bytes: self.scratch.capacity() * std::mem::size_of::<[f32; 2]>(),
            playing: st.playing && !st.suspended,
        }
    }
    fn failed(&mut self, what: String) {
        self.shared.st().playing = false;
        self.stream = None;
        #[cfg(feature = "video")]
        {
            self.video = None;
        }
        self.emit(PlayerEvent::Error(format!("media decode error: {what}")));
    }
}

fn panic_text(e: &(dyn std::any::Any + Send)) -> String {
    e.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| e.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_owned())
}

/// The audio players' hub: one thread for every audio-only player in the process, started on first use.
fn hub() -> Sender<HubMsg> {
    static HUB: OnceLock<Mutex<Sender<HubMsg>>> = OnceLock::new();
    HUB.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("PartiiAudioHub".to_owned())
            .spawn(move || run_hub(rx))
            .expect("Failed to spawn the audio player hub");
        Mutex::new(tx)
    })
    .lock()
    .unwrap()
    .clone()
}

fn run_hub<P: HubPlayer>(rx: Receiver<HubMsg<P>>) {
    let mut players: HashMap<u64, P> = HashMap::new();
    // Runs one call into a player; a panic drops that player (after `failed`) and nothing else.
    fn guard<P: HubPlayer, R>(players: &mut HashMap<u64, P>, key: u64, f: impl FnOnce(&mut P) -> R) -> Option<R> {
        let player = players.get_mut(&key)?;
        match catch_unwind(AssertUnwindSafe(|| f(&mut *player))) {
            Ok(r) => Some(r),
            Err(e) => {
                let what = panic_text(&*e);
                warn!("audio hub: player {key} panicked ({what}); dropping it, the others play on");
                if let Some(mut p) = players.remove(&key) {
                    let _ = catch_unwind(AssertUnwindSafe(|| p.failed(what)));
                    let _ = catch_unwind(AssertUnwindSafe(move || drop(p)));
                }
                None
            },
        }
    }
    loop {
        // Tick every TICK while a player plays; otherwise wait for the next command.
        let keys: Vec<u64> = players.keys().copied().collect();
        let mut tick = false;
        for key in keys {
            tick |= guard(&mut players, key, |p| p.needs_tick()).unwrap_or(false);
        }
        let first = if tick {
            match rx.recv_timeout(TICK) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => break,
            }
        };
        let mut next = first;
        while let Some(msg) = next.take() {
            match msg {
                HubMsg::Add(key, player) => {
                    players.insert(key, *player);
                    guard(&mut players, key, |p| p.start());
                },
                HubMsg::Cmd(key, Cmd::Quit) => {
                    if let Some(p) = players.remove(&key) {
                        let _ = catch_unwind(AssertUnwindSafe(move || drop(p)));
                    }
                    if stats::enabled() {
                        let held: Vec<_> = players.values().map(|p| p.held()).collect();
                        stats::write(true, &held);
                    }
                },
                HubMsg::Cmd(key, cmd) => {
                    guard(&mut players, key, |p| p.handle(cmd));
                },
                HubMsg::Wake => {},
            }
            next = rx.try_recv().ok();
        }
        let keys: Vec<u64> = players.keys().copied().collect();
        for key in keys {
            guard(&mut players, key, |p| p.step());
        }
        if tick && stats::enabled() {
            let held: Vec<_> = players.values().map(|p| p.held()).collect();
            stats::write(false, &held);
        }
    }
}

pub struct NativePlayer {
    id: usize,
    shared: Arc<PlayerShared>,
    cmd: Mutex<Route>,
    data: Mutex<Vec<u8>>,
    input_size: Mutex<Option<u64>>,
    opened: Mutex<bool>,
    /// The user's intent (play/pause), as opposed to `PlayState::playing`, which also waits for data.
    want_play: Mutex<bool>,
}

impl NativePlayer {
    pub fn new(
        id: usize,
        sender: GenericCallback<PlayerEvent>,
        renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    ) -> Self {
        let shared = Arc::new(PlayerShared {
            state: Mutex::new(PlayState::new()),
            renderer,
            renderer_carry: Mutex::new(0.),
        });
        let source: Arc<dyn OutputSource> = shared.clone();
        output().add_source(Arc::downgrade(&source) as Weak<dyn OutputSource>);
        let own_thread = video_renderer.is_some();
        let player = PlayerThread::new(shared.clone(), sender, video_renderer);
        let route = if own_thread {
            let (tx, rx) = mpsc::channel();
            thread::Builder::new()
                .name("PartiiVideoPlayer".to_owned())
                .spawn(move || player.run(rx))
                .expect("Failed to spawn the player thread");
            Route::Own(tx)
        } else {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let key = NEXT.fetch_add(1, Ordering::Relaxed);
            let hub = hub();
            let _ = hub.send(HubMsg::Add(key, Box::new(player)));
            Route::Hub(hub, key)
        };
        Self {
            id,
            shared,
            cmd: Mutex::new(route),
            data: Mutex::new(Vec::new()),
            input_size: Mutex::new(None),
            opened: Mutex::new(false),
            want_play: Mutex::new(false),
        }
    }

    fn send(&self, cmd: Cmd) {
        match &*self.cmd.lock().unwrap() {
            Route::Own(tx) => {
                let _ = tx.send(cmd);
            },
            Route::Hub(hub, key) => {
                let _ = hub.send(HubMsg::Cmd(*key, cmd));
            },
        }
    }

    /// Lets a hub player tick again after a change made outside the commands (resume).
    fn wake(&self) {
        if let Route::Hub(hub, _) = &*self.cmd.lock().unwrap() {
            let _ = hub.send(HubMsg::Wake);
        }
    }

    fn open_if_complete(&self, force: bool) {
        let mut opened = self.opened.lock().unwrap();
        if *opened {
            return;
        }
        let mut data = self.data.lock().unwrap();
        let complete = force
            || self
                .input_size
                .lock()
                .unwrap()
                .is_some_and(|size| size > 0 && data.len() as u64 >= size);
        if complete && !data.is_empty() {
            *opened = true;
            let bytes = take_input(&mut data);
            drop(data);
            self.send(Cmd::Open(bytes));
        }
    }
}

/// Reserve room for the whole announced input once, instead of doubling as chunks arrive.
fn reserve_input(data: &mut Vec<u8>, input_size: Option<u64>) {
    let Some(size) = input_size else { return };
    let want = size.min(MAX_RESERVE) as usize;
    if want > data.capacity() {
        let cap = data.capacity();
        data.reserve_exact(want - data.len());
        stats::pending(cap, data.capacity());
    }
}

/// Move the fetched bytes out for the decoder (one copy of the file, not two), trimmed to their length.
fn take_input(data: &mut Vec<u8>) -> Arc<Vec<u8>> {
    let cap = data.capacity();
    let mut bytes = std::mem::take(data);
    stats::pending(cap, 0);
    if bytes.capacity() > bytes.len() + bytes.len() / 16 {
        bytes.shrink_to_fit();
    }
    Arc::new(bytes)
}

impl Drop for NativePlayer {
    fn drop(&mut self) {
        stats::pending(self.data.get_mut().map_or(0, |d| d.capacity()), 0);
        self.send(Cmd::Quit);
    }
}

impl Player for NativePlayer {
    fn play(&self) -> Result<(), PlayerError> {
        *self.want_play.lock().unwrap() = true;
        self.send(Cmd::Play);
        Ok(())
    }

    fn pause(&self) -> Result<(), PlayerError> {
        *self.want_play.lock().unwrap() = false;
        self.send(Cmd::Pause);
        Ok(())
    }

    fn paused(&self) -> bool {
        !*self.want_play.lock().unwrap()
    }

    fn can_resume(&self) -> bool {
        true
    }

    fn stop(&self) -> Result<(), PlayerError> {
        self.pause()
    }

    fn seek(&self, time: f64) -> Result<(), PlayerError> {
        self.send(Cmd::Seek(time.max(0.)));
        Ok(())
    }

    fn seekable(&self) -> Vec<Range<f64>> {
        // Everything is in memory once loaded; the DOM only needs a non-empty range.
        vec![0.0..f64::MAX]
    }

    fn set_mute(&self, muted: bool) -> Result<(), PlayerError> {
        self.shared.st().muted = muted;
        Ok(())
    }

    fn muted(&self) -> bool {
        self.shared.st().muted
    }

    fn set_volume(&self, volume: f64) -> Result<(), PlayerError> {
        self.shared.st().volume = volume.clamp(0., 1.) as f32;
        Ok(())
    }

    fn volume(&self) -> f64 {
        self.shared.st().volume as f64
    }

    fn set_input_size(&self, size: u64) -> Result<(), PlayerError> {
        *self.input_size.lock().unwrap() = Some(size);
        {
            let opened = self.opened.lock().unwrap();
            if !*opened {
                reserve_input(&mut self.data.lock().unwrap(), Some(size));
            }
        }
        self.open_if_complete(false);
        Ok(())
    }

    fn set_seekable(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_download_buffering_enabled(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError> {
        self.shared.st().playback_rate = playback_rate.clamp(0., 16.);
        Ok(())
    }

    fn playback_rate(&self) -> f64 {
        self.shared.st().playback_rate
    }

    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError> {
        if *self.opened.lock().unwrap() {
            // A refetch after we already have the whole file (e.g. a DOM-side seek refetch).
            return Ok(());
        }
        {
            let input_size = *self.input_size.lock().unwrap();
            let mut held = self.data.lock().unwrap();
            reserve_input(&mut held, input_size);
            let cap = held.capacity();
            held.extend_from_slice(&data);
            stats::pending(cap, held.capacity());
        }
        self.open_if_complete(false);
        Ok(())
    }

    fn end_of_stream(&self) -> Result<(), PlayerError> {
        self.open_if_complete(true);
        Ok(())
    }

    fn buffered(&self) -> Vec<Range<f64>> {
        match self.shared.st().duration {
            Some(d) => vec![0.0..d],
            None => vec![],
        }
    }

    fn set_stream(&self, _: &MediaStreamId, _: bool) -> Result<(), PlayerError> {
        Err(PlayerError::SetStreamFailed)
    }

    fn render_use_gl(&self) -> bool {
        false
    }

    fn set_audio_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }

    fn set_video_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}

impl MediaInstance for NativePlayer {
    fn get_id(&self) -> usize {
        self.id
    }

    fn mute(&self, val: bool) -> Result<(), MediaInstanceError> {
        self.shared.st().context_muted = val;
        Ok(())
    }

    fn suspend(&self) -> Result<(), MediaInstanceError> {
        self.shared.st().suspended = true;
        Ok(())
    }

    fn resume(&self) -> Result<(), MediaInstanceError> {
        self.shared.st().suspended = false;
        self.wake();
        Ok(())
    }
}

/// An in-memory media source that symphonia can seek in, sharing the bytes between reopenings.
pub(crate) struct SharedBytes(pub(crate) Cursor<Arc<Vec<u8>>>);

impl Read for SharedBytes {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let pos = self.0.position() as usize;
        let data = self.0.get_ref();
        // A seek may leave the position past the end (Seek allows it); reading there is EOF,
        // not a slice out of range (WPT media track tests panicked here, 12-05).
        if pos >= data.len() {
            return Ok(0);
        }
        let n = buf.len().min(data.len() - pos);
        buf[..n].copy_from_slice(&data[pos..pos + n]);
        self.0.set_position((pos + n) as u64);
        Ok(n)
    }
}

impl Seek for SharedBytes {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let len = self.0.get_ref().len() as i64;
        let new = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(o) => len + o,
            SeekFrom::Current(o) => self.0.position() as i64 + o,
        };
        if new < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        self.0.set_position(new as u64);
        Ok(new as u64)
    }
}

impl MediaSource for SharedBytes {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.0.get_ref().len() as u64)
    }
}

struct Stream {
    bytes: Arc<Vec<u8>>,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    rate: u32,
    sample_buf: Option<SampleBuffer<f32>>,
    sample_buf_key: Option<(u64, symphonia::core::audio::SignalSpec)>,
    /// Drop decoded frames before this timestamp (accurate seeking).
    skip_until_ts: u64,
    /// The decoder reached the end of the stream.
    finished: bool,
}

fn open_stream(bytes: Arc<Vec<u8>>) -> Result<(Stream, Option<f64>), String> {
    let source = SharedBytes(Cursor::new(bytes.clone()));
    let mss = MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
    let probed = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("unsupported media: {e}"))?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| {
            t.codec_params.codec != CODEC_TYPE_NULL
                && crate::codecs::codecs()
                    .get_codec(t.codec_params.codec)
                    .is_some()
        })
        .ok_or_else(|| "no decodable audio track".to_owned())?;
    let decoder = crate::codecs::codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("no decoder: {e}"))?;
    let rate = track.codec_params.sample_rate.unwrap_or(0);
    let duration = match (track.codec_params.n_frames, track.codec_params.time_base) {
        (Some(n), Some(tb)) => {
            let t = tb.calc_time(n);
            Some(t.seconds as f64 + t.frac)
        },
        (Some(n), None) if rate > 0 => Some(n as f64 / rate as f64),
        _ => None,
    };
    let track_id = track.id;
    Ok((
        Stream {
            bytes,
            format,
            decoder,
            track_id,
            rate,
            sample_buf: None,
            sample_buf_key: None,
            skip_until_ts: 0,
            finished: false,
        },
        duration,
    ))
}

impl Stream {
    /// Decode the next packet into stereo frames. `None` at the end of the stream.
    fn next_frames(&mut self, out: &mut Vec<[f32; 2]>) -> Option<()> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::ResetRequired) => {
                    // A chained stream changed parameters; rebuild the decoder.
                    let track = self.format.default_track()?;
                    self.track_id = track.id;
                    self.decoder = crate::codecs::codecs()
                        .make(&track.codec_params, &DecoderOptions::default())
                        .ok()?;
                    continue;
                },
                Err(_) => {
                    self.finished = true;
                    return None;
                },
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let ts = packet.ts();
            let audio = match self.decoder.decode(&packet) {
                Ok(a) => a,
                Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => continue,
                Err(_) => {
                    self.finished = true;
                    return None;
                },
            };
            let spec = *audio.spec();
            let n_chans = spec.channels.count();
            let frames = audio.frames();
            if n_chans == 0 || frames == 0 {
                continue;
            }
            self.rate = spec.rate;
            let cap = audio.capacity() as u64;
            if self.sample_buf_key != Some((cap, spec)) {
                self.sample_buf = Some(SampleBuffer::new(cap, spec));
                self.sample_buf_key = Some((cap, spec));
            }
            let buf = self.sample_buf.as_mut().unwrap();
            buf.copy_interleaved_ref(audio);
            let samples = buf.samples();
            let skip = self.skip_until_ts.saturating_sub(ts).min(frames as u64) as usize;
            if skip >= frames {
                continue;
            }
            self.skip_until_ts = 0;
            out.extend(samples.chunks_exact(n_chans).skip(skip).map(|f| {
                if n_chans == 1 {
                    [f[0], f[0]]
                } else {
                    [f[0], f[1]]
                }
            }));
            return Some(());
        }
    }

    /// Seek to `time` seconds. Returns false if the format can't seek (the caller reopens).
    fn seek(&mut self, time: f64) -> bool {
        let result = self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: Time::from(time),
                track_id: Some(self.track_id),
            },
        );
        match result {
            Ok(seeked) => {
                self.decoder.reset();
                self.skip_until_ts = seeked.required_ts;
                self.finished = false;
                true
            },
            Err(e) => {
                warn!("player: seek to {time} failed ({e}); decoding from the start");
                false
            },
        }
    }
}

/// A picture handed to the video renderer.
#[cfg(feature = "video")]
struct RawFrame(Arc<Vec<u8>>);

#[cfg(feature = "video")]
impl Buffer for RawFrame {
    fn to_vec(&self) -> Option<VideoFrameData> {
        Some(VideoFrameData::Raw(self.0.clone()))
    }
}

#[cfg(feature = "video")]
struct VideoState {
    stream: crate::webm::VideoStream,
    renderer: Arc<Mutex<dyn VideoFrameRenderer>>,
    /// Decoded pictures, in presentation order.
    queue: VecDeque<crate::webm::Picture>,
    /// After a seek: pictures before this time only replace each other (the last one before
    /// the target is shown if none starts exactly there).
    seek_target: Option<f64>,
    /// The presentation time of the picture on screen.
    shown: Option<f64>,
    scratch: Vec<crate::webm::Picture>,
}

#[cfg(feature = "video")]
impl VideoState {
    /// The video has shown its last picture.
    fn done(&self) -> bool {
        self.stream.finished && self.queue.is_empty()
    }
}

struct PlayerThread {
    shared: Arc<PlayerShared>,
    events: GenericCallback<PlayerEvent>,
    stream: Option<Stream>,
    duration: Option<f64>,
    want_play: bool,
    ended_sent: bool,
    last_position: Instant,
    scratch: Vec<[f32; 2]>,
    #[cfg_attr(not(feature = "video"), allow(dead_code))]
    video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    #[cfg(feature = "video")]
    video: Option<VideoState>,
    /// The playback position (seconds): the audio's while it plays, else advanced by wall time.
    clock: f64,
    clock_tick: Instant,
}

impl PlayerThread {
    fn new(
        shared: Arc<PlayerShared>,
        events: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
    ) -> Self {
        Self {
            shared,
            events,
            stream: None,
            duration: None,
            want_play: false,
            ended_sent: false,
            last_position: Instant::now(),
            scratch: Vec::new(),
            video_renderer,
            #[cfg(feature = "video")]
            video: None,
            clock: 0.,
            clock_tick: Instant::now(),
        }
    }

    #[cfg(feature = "video")]
    fn has_video(&self) -> bool {
        self.video.is_some()
    }

    #[cfg(not(feature = "video"))]
    fn has_video(&self) -> bool {
        false
    }

    /// A file is open (audio, video or both).
    fn is_open(&self) -> bool {
        self.stream.is_some() || self.has_video()
    }

    /// Advances `clock`: to the audio position while the audio plays, else by wall time.
    fn tick_clock(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.clock_tick).as_secs_f64();
        self.clock_tick = now;
        let st = self.shared.st();
        let audio_live = self
            .stream
            .as_ref()
            .is_some_and(|s| !(s.finished && st.fifo.is_empty()));
        if audio_live {
            self.clock = st.position();
        } else if st.playing && !st.suspended {
            self.clock += dt * st.playback_rate;
        }
    }

    fn set_duration(&mut self, duration: Option<f64>) {
        self.duration = duration;
        self.shared.st().duration = duration;
    }

    fn emit(&self, event: PlayerEvent) {
        log::debug!("player event: {event:?}");
        if matches!(event, PlayerEvent::Error(_)) {
            stats::ERRORS.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(e) = self.events.send(event) {
            warn!("player: could not send event: {e:?}");
        }
    }

    /// The DOM holds the fetched bytes back until the player asks for data.
    fn start(&self) {
        self.emit(PlayerEvent::NeedData);
    }

    /// Whether time moves for this player (it plays, unsuspended, not yet at its end): only then does
    /// it need fill and report every TICK. A paused player changes only on a command.
    fn needs_tick(&self) -> bool {
        if !self.is_open() || self.ended_sent {
            return false;
        }
        let st = self.shared.st();
        st.playing && !st.suspended
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        self.start();
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {},
            }
            self.fill();
            self.report();
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        if log::log_enabled!(log::Level::Debug) {
            let name = match &cmd {
                Cmd::Open(b) => format!("open ({} bytes)", b.len()),
                Cmd::Play => "play".to_owned(),
                Cmd::Pause => "pause".to_owned(),
                Cmd::Seek(t) => format!("seek {t}"),
                Cmd::Quit => "quit".to_owned(),
            };
            log::debug!("player command: {name}");
        }
        match cmd {
            Cmd::Open(bytes) => self.open(bytes),
            Cmd::Play => {
                self.want_play = true;
                if self.is_open() {
                    self.set_playing(true);
                }
            },
            Cmd::Pause => {
                self.want_play = false;
                if self.is_open() {
                    self.set_playing(false);
                }
            },
            Cmd::Seek(time) => self.seek(time),
            Cmd::Quit => {},
        }
    }

    fn set_playing(&mut self, playing: bool) {
        let changed = {
            let mut st = self.shared.st();
            let changed = st.playing != playing;
            st.playing = playing;
            changed
        };
        if changed {
            self.emit(PlayerEvent::StateChanged(if playing {
                PlaybackState::Playing
            } else {
                PlaybackState::Paused
            }));
        }
    }

    /// Opens the video track for a `<video>` element (one with a renderer). Its error, if any,
    /// is returned for when there is no audio either.
    #[cfg(feature = "video")]
    fn open_video(&mut self, bytes: &Arc<Vec<u8>>) -> Result<(), String> {
        let Some(renderer) = self.video_renderer.clone() else {
            return Err("no video renderer".to_owned());
        };
        let stream = crate::webm::VideoStream::open(bytes.clone())?;
        self.video = Some(VideoState {
            stream,
            renderer,
            queue: VecDeque::new(),
            seek_target: None,
            shown: None,
            scratch: Vec::new(),
        });
        Ok(())
    }

    #[cfg(not(feature = "video"))]
    fn open_video(&mut self, _: &Arc<Vec<u8>>) -> Result<(), String> {
        Err("video is not built in".to_owned())
    }

    /// The video track's size and duration, if there is one.
    fn video_info(&self) -> Option<(u32, u32, Option<f64>)> {
        #[cfg(feature = "video")]
        if let Some(v) = self.video.as_ref() {
            return Some((v.stream.width, v.stream.height, v.stream.duration));
        }
        None
    }

    fn open(&mut self, bytes: Arc<Vec<u8>>) {
        let audio = open_stream(bytes.clone());
        let video = self.open_video(&bytes);
        let (stream, audio_duration) = match audio {
            Ok((stream, duration)) => (Some(stream), duration),
            Err(e) => {
                if video.is_err() {
                    self.emit(PlayerEvent::Error(e));
                    return;
                }
                (None, None)
            },
        };
        if let Err(e) = &video {
            if self.video_renderer.is_some() {
                log::debug!("player: no video ({e})");
            }
        }
        {
            let mut st = self.shared.st();
            st.src_rate = stream.as_ref().map_or(0, |s| s.rate);
            st.fifo.clear();
            st.at_end = false;
            st.base_time = 0.;
            st.consumed = 0;
        }
        let has_audio = stream.is_some();
        self.stream = stream;
        self.clock = 0.;
        self.clock_tick = Instant::now();
        let video_info = self.video_info();
        let duration = match (audio_duration, video_info.and_then(|v| v.2)) {
            (Some(a), Some(v)) => Some(a.max(v)),
            (a, v) => a.or(v),
        };
        self.set_duration(duration);
        let (width, height) = video_info.map_or((0, 0), |v| (v.0, v.1));
        let metadata = Metadata {
            duration: duration.map(Duration::from_secs_f64),
            width,
            height,
            format: String::new(),
            is_seekable: true,
            video_tracks: if video_info.is_some() {
                vec!["video".to_owned()]
            } else {
                vec![]
            },
            audio_tracks: if has_audio {
                vec!["audio".to_owned()]
            } else {
                vec![]
            },
            is_live: false,
            title: None,
        };
        self.emit(PlayerEvent::MetadataUpdated(metadata));
        if let Some(d) = duration {
            self.emit(PlayerEvent::DurationChanged(Some(Duration::from_secs_f64(
                d,
            ))));
        }
        // Preroll: decode a little (and show the first picture) before reporting we can play.
        self.fill();
        self.present();
        if self.want_play {
            self.set_playing(true);
        } else {
            self.emit(PlayerEvent::StateChanged(PlaybackState::Paused));
        }
    }

    fn seek(&mut self, time: f64) {
        if !self.is_open() {
            return;
        }
        let time = match self.duration {
            Some(d) => time.min(d),
            None => time,
        };
        #[cfg(feature = "video")]
        if let Some(v) = self.video.as_mut() {
            v.stream.seek(time);
            v.queue.clear();
            v.seek_target = Some(time);
            v.shown = None;
        }
        self.clock = time;
        self.clock_tick = Instant::now();
        if let Some(stream) = self.stream.as_mut() &&
            !stream.seek(time)
        {
            // Reopen and skip forward by decoding.
            let bytes = stream.bytes.clone();
            match open_stream(bytes) {
                Ok((mut s, _)) => {
                    let rate = s.rate.max(1) as u64;
                    s.skip_until_ts = (time * rate as f64) as u64;
                    *stream = s;
                },
                Err(e) => {
                    self.emit(PlayerEvent::Error(e));
                    return;
                },
            }
        }
        {
            let mut st = self.shared.st();
            st.fifo.clear();
            st.at_end = false;
            st.base_time = time;
            st.consumed = 0;
        }
        self.ended_sent = false;
        self.fill();
        self.present();
        self.emit(PlayerEvent::SeekDone(time));
        self.emit(PlayerEvent::PositionChanged(time));
        self.last_position = Instant::now();
    }

    fn fill(&mut self) {
        self.fill_video();
        let active = {
            let st = self.shared.st();
            (self.want_play || st.playing) && !st.suspended
        };
        let Some(finished) = self.stream.as_ref().map(|s| s.finished) else {
            return;
        };
        if active && !finished {
            self.decode_ahead(LOW_WATER_SECS, HIGH_WATER_SECS);
        } else {
            if !finished {
                self.decode_ahead(PREROLL_SECS, PREROLL_SECS);
            }
            self.release_spare();
        }
    }

    /// Not playing (or the stream is decoded to its end): give back the scratch and the FIFO's spare capacity.
    fn release_spare(&mut self) {
        if self.scratch.capacity() > 0 {
            self.scratch = Vec::new();
        }
        self.shared.st().fifo.trim();
    }

    /// Decode until `high` seconds are queued, if fewer than `low` are.
    fn decode_ahead(&mut self, low: f64, high: f64) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let rate = stream.rate.max(1) as f64;
        let level = self.shared.st().fifo.len();
        if (level as f64) >= low * rate {
            return;
        }
        let target = (high * rate) as usize;
        self.scratch.clear();
        while level + self.scratch.len() < target {
            if stream.next_frames(&mut self.scratch).is_none() {
                break;
            }
        }
        let mut st = self.shared.st();
        st.src_rate = stream.rate;
        st.fifo.extend(self.scratch.drain(..));
        if stream.finished {
            // Let the resampler play out the last frames.
            st.fifo.flush();
            st.at_end = true;
        }
    }

    /// Decodes pictures until a few are queued ahead of the clock.
    #[cfg(feature = "video")]
    fn fill_video(&mut self) {
        let Some(v) = self.video.as_mut() else {
            return;
        };
        while v.queue.len() < VIDEO_AHEAD && !v.stream.finished {
            v.stream.next(&mut v.scratch);
            for pic in v.scratch.drain(..) {
                match v.seek_target {
                    Some(target) if pic.ts < target - 1e-6 => {
                        v.queue.clear();
                        v.queue.push_back(pic);
                    },
                    _ => {
                        v.seek_target = None;
                        v.queue.push_back(pic);
                    },
                }
            }
        }
    }

    #[cfg(not(feature = "video"))]
    fn fill_video(&mut self) {}

    /// Shows the latest picture the clock has reached (the first one before any is shown).
    #[cfg(feature = "video")]
    fn present(&mut self) {
        let clock = self.clock;
        let Some(v) = self.video.as_mut() else {
            return;
        };
        let mut next = None;
        while v.queue.front().is_some_and(|p| p.ts <= clock + 1e-6) {
            next = v.queue.pop_front();
        }
        if next.is_none() && v.shown.is_none() {
            next = v.queue.pop_front();
        }
        let Some(pic) = next else {
            return;
        };
        v.shown = Some(pic.ts);
        let frame = VideoFrame::new(
            pic.width as i32,
            pic.height as i32,
            Arc::new(RawFrame(Arc::new(pic.bgra))),
        );
        if let Some(frame) = frame {
            v.renderer.lock().unwrap().render(frame);
            self.emit(PlayerEvent::VideoFrameUpdated);
        }
    }

    #[cfg(not(feature = "video"))]
    fn present(&mut self) {}

    #[cfg(feature = "video")]
    fn video_done(&self) -> bool {
        self.video.as_ref().is_none_or(VideoState::done)
    }

    #[cfg(not(feature = "video"))]
    fn video_done(&self) -> bool {
        true
    }

    fn report(&mut self) {
        if !self.is_open() {
            return;
        }
        self.tick_clock();
        self.present();
        let (playing, empty) = {
            let st = self.shared.st();
            (st.playing && !st.suspended, st.fifo.is_empty())
        };
        let position = self.clock;
        if !playing {
            return;
        }
        let audio_done = self.stream.as_ref().is_none_or(|s| s.finished && empty);
        if audio_done && self.video_done() {
            if !self.ended_sent {
                self.ended_sent = true;
                // Make the final position the duration, so the DOM sees playback reach the end.
                let end = match self.duration {
                    Some(d) if (d - position).abs() < 0.5 => d,
                    _ => {
                        self.set_duration(Some(position));
                        self.emit(PlayerEvent::DurationChanged(Some(Duration::from_secs_f64(
                            position,
                        ))));
                        position
                    },
                };
                self.emit(PlayerEvent::PositionChanged(end));
                self.emit(PlayerEvent::EndOfStream);
            }
            return;
        }
        if self.last_position.elapsed() >= POSITION_INTERVAL {
            self.last_position = Instant::now();
            self.emit(PlayerEvent::PositionChanged(position));
        }
    }
}

#[cfg(test)]
mod hub_tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A stand-in player: always playing, counts its steps, panics in `step` or `handle` when told to.
    struct Fake {
        steps: Arc<AtomicUsize>,
        failed: Arc<Mutex<Option<String>>>,
        panic_step: bool,
        panic_handle: bool,
    }

    impl HubPlayer for Fake {
        fn start(&mut self) {}
        fn handle(&mut self, _: Cmd) {
            if self.panic_handle {
                panic!("bad command");
            }
        }
        fn needs_tick(&self) -> bool {
            true
        }
        fn step(&mut self) {
            if self.panic_step {
                panic!("bad frame");
            }
            self.steps.fetch_add(1, Ordering::Relaxed);
        }
        fn failed(&mut self, what: String) {
            *self.failed.lock().unwrap() = Some(what);
        }
    }

    fn fake(panic_step: bool, panic_handle: bool) -> (Fake, Arc<AtomicUsize>, Arc<Mutex<Option<String>>>) {
        let steps = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(Mutex::new(None));
        let f = Fake { steps: steps.clone(), failed: failed.clone(), panic_step, panic_handle };
        (f, steps, failed)
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_panicking_player_leaves_the_others_playing() {
        let (tx, rx) = mpsc::channel::<HubMsg<Fake>>();
        let hub = thread::spawn(move || run_hub(rx));
        let (good, good_steps, good_failed) = fake(false, false);
        let (bad, bad_steps, bad_failed) = fake(true, false);
        let (bad_cmd, _, bad_cmd_failed) = fake(false, true);
        tx.send(HubMsg::Add(1, Box::new(good))).unwrap();
        tx.send(HubMsg::Add(2, Box::new(bad))).unwrap();
        tx.send(HubMsg::Add(3, Box::new(bad_cmd))).unwrap();
        tx.send(HubMsg::Cmd(3, Cmd::Play)).unwrap();
        wait_for("both failures reported", || bad_failed.lock().unwrap().is_some() && bad_cmd_failed.lock().unwrap().is_some());
        assert_eq!(bad_failed.lock().unwrap().as_deref(), Some("bad frame"));
        assert_eq!(bad_cmd_failed.lock().unwrap().as_deref(), Some("bad command"));
        assert_eq!(bad_steps.load(Ordering::Relaxed), 0);
        // The hub is still alive and still ticks the good player.
        let at = good_steps.load(Ordering::Relaxed);
        wait_for("the good player to keep stepping", || good_steps.load(Ordering::Relaxed) >= at + 10);
        assert!(good_failed.lock().unwrap().is_none());
        // Commands to the dropped players are ignored, not a panic.
        tx.send(HubMsg::Cmd(2, Cmd::Play)).unwrap();
        tx.send(HubMsg::Cmd(1, Cmd::Quit)).unwrap();
        drop(tx);
        hub.join().expect("the hub thread must not panic");
    }

    #[test]
    fn shared_bytes_read_past_the_end_is_eof() {
        let mut b = SharedBytes(Cursor::new(Arc::new(vec![1u8, 2, 3, 4])));
        let mut buf = [0u8; 8];
        // Seek allows positions past the end; a read there is EOF (0 bytes), not a panic.
        assert_eq!(b.seek(SeekFrom::Start(99_619_837)).unwrap(), 99_619_837);
        assert_eq!(b.read(&mut buf).unwrap(), 0);
        assert_eq!(b.seek(SeekFrom::End(0)).unwrap(), 4);
        assert_eq!(b.read(&mut buf).unwrap(), 0);
        assert_eq!(b.seek(SeekFrom::Start(2)).unwrap(), 2);
        assert_eq!(b.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], &[3, 4]);
    }

    fn test_shared() -> PlayerShared {
        PlayerShared {
            state: Mutex::new(PlayState::new()),
            renderer: None,
            renderer_carry: Mutex::new(0.),
        }
    }

    #[test]
    fn a_short_read_while_playing_is_an_underrun_unless_at_the_end() {
        let sh = test_shared();
        {
            let mut st = sh.st();
            st.src_rate = 48000;
            st.playing = true;
            st.fifo.extend(std::iter::repeat_n([0.1f32; 2], 100));
        }
        let mut out = vec![0f32; 2 * 256];
        sh.mix(&mut out, 2, 48000);
        {
            let st = sh.st();
            assert_eq!(st.underruns, 1);
            assert!(st.underrun_frames >= 150, "{}", st.underrun_frames);
        }
        // At the end of the stream a short read is the end, not a gap.
        sh.st().at_end = true;
        sh.mix(&mut out, 2, 48000);
        assert_eq!(sh.st().underruns, 1);
        // A full read is not an underrun.
        {
            let mut st = sh.st();
            st.at_end = false;
            st.fifo.extend(std::iter::repeat_n([0.1f32; 2], 4000));
        }
        sh.mix(&mut out, 2, 48000);
        assert_eq!(sh.st().underruns, 1);
        // Paused: nothing is read, nothing counted.
        sh.st().playing = false;
        sh.st().fifo.clear();
        sh.mix(&mut out, 2, 48000);
        assert_eq!(sh.st().underruns, 1);
    }

    #[test]
    fn the_announced_input_is_reserved_once_and_moved_not_copied() {
        let mut data = Vec::new();
        reserve_input(&mut data, Some(1000));
        assert!(data.capacity() >= 1000);
        let ptr = data.as_ptr();
        for _ in 0..10 {
            data.extend_from_slice(&[7u8; 100]);
        }
        assert_eq!(data.as_ptr(), ptr, "no reallocation while the announced bytes arrive");
        let bytes = take_input(&mut data);
        assert_eq!(bytes.len(), 1000);
        assert_eq!(bytes.as_ptr(), ptr, "the decoder gets the same buffer, not a copy");
        assert_eq!(data.capacity(), 0, "the player keeps nothing");
        // Size unknown: whatever arrived, trimmed to its length.
        let mut data = Vec::with_capacity(4096);
        data.extend_from_slice(&[1u8; 100]);
        let bytes = take_input(&mut data);
        assert_eq!(bytes.len(), 100);
        assert!(bytes.capacity() <= 106, "{}", bytes.capacity());
        // No announced size, or a smaller one than already reserved: nothing changes.
        let mut data = Vec::with_capacity(64);
        reserve_input(&mut data, None);
        reserve_input(&mut data, Some(10));
        assert_eq!(data.capacity(), 64);
    }

    /// A mono 16-bit PCM WAV of `secs` seconds of a 440 Hz tone.
    fn wav(secs: f64, rate: u32) -> Vec<u8> {
        let n = (secs * rate as f64) as u32;
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + n * 2).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&(rate * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(n * 2).to_le_bytes());
        for i in 0..n {
            let v = ((i as f64 * 440. * 2. * std::f64::consts::PI / rate as f64).sin() * 8000.) as i16;
            w.extend_from_slice(&v.to_le_bytes());
        }
        w
    }

    fn test_player() -> PlayerThread {
        let events = GenericCallback::new(|_| {}).expect("callback");
        PlayerThread::new(Arc::new(test_shared()), events, None)
    }

    #[test]
    fn decodes_ahead_only_while_playing() {
        let rate = 44100;
        let mut p = test_player();
        p.open(Arc::new(wav(4., rate)));
        let secs = |p: &PlayerThread| p.shared.st().fifo.len() as f64 / rate as f64;
        // Opened, not playing: a preroll only, and no scratch kept.
        let pre = secs(&p);
        assert!(pre >= PREROLL_SECS && pre < PREROLL_SECS + 0.2, "preroll {pre} s");
        assert_eq!(p.scratch.capacity(), 0);
        // Playing: today's decode-ahead.
        p.handle(Cmd::Play);
        p.fill();
        let ahead = secs(&p);
        assert!(ahead >= HIGH_WATER_SECS - 0.05, "playing {ahead} s");
        // Paused and rewound (a sound pool's reset): back to a preroll, the FIFO's capacity given back.
        p.handle(Cmd::Pause);
        p.handle(Cmd::Seek(0.));
        p.fill();
        let st = p.shared.st();
        let len = st.fifo.len();
        assert!((len as f64 / rate as f64) < PREROLL_SECS + 0.2, "rewound {len} frames");
        assert!(st.fifo.capacity_bytes() <= (2 * (len + 7) + 1024) * 8, "capacity {} for {len} frames", st.fifo.capacity_bytes());
        drop(st);
        assert_eq!(p.scratch.capacity(), 0);
    }

    #[test]
    fn a_played_out_file_ends_without_underruns() {
        let rate = 44100;
        let mut p = test_player();
        p.open(Arc::new(wav(1.5, rate)));
        p.handle(Cmd::Play);
        let mut out = vec![0f32; 2 * 441];
        // 10 ms output callbacks at the file's rate, the player stepping every 15 ms of them (the hub's TICK).
        for i in 0..400 {
            p.shared.mix(&mut out, 2, rate);
            if i % 3 == 0 {
                p.fill();
            }
        }
        let st = p.shared.st();
        assert!(st.at_end);
        assert_eq!(st.underruns, 0, "{} frames missing", st.underrun_frames);
    }
}

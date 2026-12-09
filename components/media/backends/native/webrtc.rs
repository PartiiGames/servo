/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! RTCPeerConnection on str0m (Partii, stream voice; runtime docs/handover/voice/STATUS.md).
//!
//! One thread per peer connection ("PartiiRtc") owns the str0m `Rtc`, its UDP sockets (one per
//! host candidate, each read by a small thread that forwards packets here) and the transceivers.
//! Everything else talks to it through one channel, so str0m's rule (mutate, then drain
//! `poll_output` to a timeout) holds by construction.
//!
//! Audio is Opus mono 48 kHz, 20 ms frames, through libopus: senders read their track from the
//! live registry (live.rs), receivers push decoded PCM into the transceiver's receiver source.
//! Local candidates are in every description; a server-reflexive one found later (STUN) is also
//! trickled (onicecandidate). Remote candidates come in the description or trickled
//! (addIceCandidate). Video transceivers are refused for now.
//!
//! No raw local IP ever reaches script (webrtc-mdns, 2026-12-08; Partii has kids on the platform):
//! a host candidate goes out as a random `<uuid>.local` name (mdns.rs), as Chrome does, and the
//! name is answered over mDNS so a peer on the same LAN still connects directly. Without mDNS
//! (no responder, PARTII_WEBRTC_MDNS=0) no host candidate is published at all (fail closed): the
//! host socket still sends ICE checks (the peer learns it as peer-reflexive), and a server-reflexive
//! candidate is published when a STUN (or TURN) server is configured; it is never a private
//! address. getStats has no candidate entries. `scrub_sdp` is the one gate every local
//! description and trickled candidate passes. Remote `.local` candidates are resolved over mDNS.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{debug, warn};
use servo_media_streams::MediaStreamType;
use servo_media_streams::live::{self, AudioFormat, AudioReader, AudioSource};
use servo_media_streams::registry::MediaStreamId;
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    BundlePolicy, DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage,
    DataChannelState, DescriptionType,
    GatheringState, IceCandidate, IceConnectionState, PeerConnectionState, ResultCallback,
    RtpDirection, RtpStats, SdpType, SessionDescription, SignalingState, TransceiverId,
    TransceiverState, WebRtcController, WebRtcControllerBackend, WebRtcDataChannelResult,
    WebRtcError, WebRtcResult, WebRtcSignaller,
};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

/// Opus at 48 kHz: 20 ms frames.
/// PARTII_WEBRTC_DEBUG=1: one stderr line per ICE/DTLS step, the candidates and the SDP's ICE lines,
/// and packet counters every 2 s (farm e2e diagnostics; nothing secret: no keys, no media).
fn rtc_debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PARTII_WEBRTC_DEBUG").is_ok_and(|v| v == "1"))
}

macro_rules! rtc_dbg {
    ($($t:tt)*) => {
        if rtc_debug() {
            eprintln!("partii-webrtc: {}", format_args!($($t)*));
        }
    };
}

/// The SDP lines that decide ICE and DTLS (candidates, ice-lite, setup, ufrag), for rtc_dbg.
fn sdp_ice_lines(sdp: &str) -> String {
    sdp.lines()
        .filter(|l| {
            l.starts_with("a=candidate") ||
                l.starts_with("a=ice-lite") ||
                l.starts_with("a=setup") ||
                l.starts_with("a=ice-ufrag") ||
                l.starts_with("m=")
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

const FRAME: usize = 960;
const RATE: u32 = 48_000;

// ---------- libopus ----------

struct OpusEncoder(*mut opusic_sys::OpusEncoder);
// SAFETY: the encoder state is only used from the thread that owns this value.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    fn new() -> Option<Self> {
        let mut err = 0;
        // SAFETY: plain libopus constructor; checked for null and the error code.
        let st = unsafe {
            opusic_sys::opus_encoder_create(
                RATE as i32,
                1,
                opusic_sys::OPUS_APPLICATION_VOIP,
                &mut err,
            )
        };
        if st.is_null() || err != opusic_sys::OPUS_OK as i32 {
            return None;
        }
        // SAFETY: valid encoder; the requests take one opus_int32 each.
        unsafe {
            opusic_sys::opus_encoder_ctl(st, opusic_sys::OPUS_SET_BITRATE_REQUEST, 32_000i32);
            opusic_sys::opus_encoder_ctl(st, opusic_sys::OPUS_SET_INBAND_FEC_REQUEST, 1i32);
            opusic_sys::opus_encoder_ctl(st, opusic_sys::OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5i32);
        }
        Some(OpusEncoder(st))
    }

    fn encode(&mut self, pcm: &[f32; FRAME], out: &mut [u8]) -> Option<usize> {
        // SAFETY: pcm holds FRAME mono samples, out is writable for its length.
        let n = unsafe {
            opusic_sys::opus_encode_float(
                self.0,
                pcm.as_ptr(),
                FRAME as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        (n > 0).then_some(n as usize)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_encoder_create, destroyed once.
        unsafe { opusic_sys::opus_encoder_destroy(self.0) }
    }
}

struct OpusDecoder(*mut opusic_sys::OpusDecoder);
// SAFETY: as for OpusEncoder.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    fn new() -> Option<Self> {
        let mut err = 0;
        // SAFETY: plain libopus constructor; checked.
        let st = unsafe { opusic_sys::opus_decoder_create(RATE as i32, 1, &mut err) };
        if st.is_null() || err != opusic_sys::OPUS_OK as i32 {
            return None;
        }
        Some(OpusDecoder(st))
    }

    /// Decode one packet (or conceal a lost one with `None`) into `out`; returns samples.
    fn decode(&mut self, packet: Option<&[u8]>, out: &mut [f32]) -> usize {
        let (ptr, len) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32),
            None => (std::ptr::null(), 0),
        };
        let frames = if packet.is_some() {
            out.len()
        } else {
            FRAME.min(out.len())
        };
        // SAFETY: out is writable for `frames` mono samples; a null packet asks for concealment.
        let n = unsafe {
            opusic_sys::opus_decode_float(self.0, ptr, len, out.as_mut_ptr(), frames as i32, 0)
        };
        n.max(0) as usize
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_decoder_create, destroyed once.
        unsafe { opusic_sys::opus_decoder_destroy(self.0) }
    }
}

// ---------- the controller (on servo-media's WebRTC thread) ----------

enum Msg {
    Packet {
        data: Vec<u8>,
        source: SocketAddr,
        destination: SocketAddr,
        at: Instant,
    },
    SetDescription(DescriptionType, SessionDescription, ResultCallback<()>),
    Create(SdpType, ResultCallback<SessionDescription>),
    AddTransceiver(
        TransceiverId,
        MediaStreamType,
        RtpDirection,
        Option<MediaStreamId>,
        AudioSource,
        MediaStreamId,
    ),
    SetDirection(TransceiverId, RtpDirection),
    /// The transceiver was made by addTrack: a remote offer's new m-line of its kind may take it
    /// (webrtc-pc "set the RTCSessionDescription", step: an addTrack transceiver with no mid).
    FromAddTrack(TransceiverId),
    Stop(TransceiverId),
    ReplaceTrack(TransceiverId, Option<MediaStreamId>, ResultCallback<()>),
    Stats(Box<dyn FnOnce(Vec<RtpStats>) + Send>),
    AddStream(MediaStreamId),
    /// A remote candidate (`candidate:…`, trickled or resolved from a `.local` name).
    AddCandidate(String),
    /// The configured ICE server's URL (the first one; RTCConfiguration.iceServers).
    Stun(String),
    /// That server's address, resolved off the peer thread.
    StunServer(SocketAddr),
    /// createDataChannel: the DOM's id (already returned to it) and the channel's parameters.
    CreateChannel(DataChannelId, ChannelConfig),
    ChannelSend(DataChannelId, DataChannelMessage),
    ChannelClose(DataChannelId),
    Quit,
}

/// servo-media's controller backend: forwards everything to the peer's own thread.
pub struct Str0mController {
    tx: Sender<Msg>,
    /// Data channel ids, shared with the peer thread (which numbers the remote ones).
    next_dc: Arc<AtomicUsize>,
}

impl Str0mController {
    pub fn new(signaller: Box<dyn WebRtcSignaller>, controller: WebRtcController) -> Self {
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        let next_dc = Arc::new(AtomicUsize::new(1));
        let next_dc2 = next_dc.clone();
        thread::Builder::new()
            .name("PartiiRtc".to_owned())
            .spawn(move || Peer::new(signaller, controller, tx2, next_dc2).run(rx))
            .expect("spawn the WebRTC thread");
        Str0mController { tx, next_dc }
    }

    fn send(&self, m: Msg) -> WebRtcResult {
        self.tx
            .send(m)
            .map_err(|_| WebRtcError::Backend("peer connection closed".into()))
    }
}

impl WebRtcControllerBackend for Str0mController {
    fn configure(&mut self, stun_server: &str, _policy: BundlePolicy) -> WebRtcResult {
        // A server-reflexive candidate from it (the only published one when mDNS is unavailable).
        // Every policy is max-bundle here.
        self.send(Msg::Stun(stun_server.to_owned()))
    }
    fn set_remote_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(DescriptionType::Remote, desc, Box::new(move |_| cb()))
    }
    fn set_local_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(DescriptionType::Local, desc, Box::new(move |_| cb()))
    }
    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        // Trickled remote candidates (Chrome's and Safari's host ones are `.local` names).
        self.send(Msg::AddCandidate(candidate.candidate))
    }
    fn create_offer(
        &mut self,
        cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        self.create_description(
            SdpType::Offer,
            Box::new(move |r| {
                if let Ok(d) = r {
                    cb(d)
                }
            }),
        )
    }
    fn create_answer(
        &mut self,
        cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        self.create_description(
            SdpType::Answer,
            Box::new(move |r| {
                if let Ok(d) = r {
                    cb(d)
                }
            }),
        )
    }
    fn add_stream(&mut self, stream: &MediaStreamId) -> WebRtcResult {
        self.send(Msg::AddStream(*stream))
    }
    // Data channels: str0m's SCTP (DCEP for in-band channels, out-of-band when negotiated). The id goes
    // back to the DOM at once; the channel opens when SCTP is up (an m=application negotiated first).
    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        let id = self.next_dc.fetch_add(1, Ordering::Relaxed);
        self.send(Msg::CreateChannel(id, channel_config(init)))?;
        Ok(id)
    }
    fn close_data_channel(&mut self, id: &DataChannelId) -> WebRtcResult {
        self.send(Msg::ChannelClose(*id))
    }
    fn send_data_channel_message(
        &mut self,
        id: &DataChannelId,
        message: &DataChannelMessage,
    ) -> WebRtcResult {
        let m = match message {
            DataChannelMessage::Text(t) => DataChannelMessage::Text(t.clone()),
            DataChannelMessage::Binary(b) => DataChannelMessage::Binary(b.clone()),
        };
        self.send(Msg::ChannelSend(*id, m))
    }
    fn internal_event(&mut self, _: InternalEvent) -> WebRtcResult {
        Ok(())
    }
    fn quit(&mut self) {
        let _ = self.tx.send(Msg::Quit);
    }
    fn add_transceiver(
        &mut self,
        id: TransceiverId,
        kind: MediaStreamType,
        direction: RtpDirection,
        send: Option<MediaStreamId>,
        receiver: AudioSource,
        receiver_track: MediaStreamId,
    ) -> WebRtcResult {
        self.send(Msg::AddTransceiver(
            id,
            kind,
            direction,
            send,
            receiver,
            receiver_track,
        ))
    }
    fn set_direction(&mut self, id: TransceiverId, direction: RtpDirection) -> WebRtcResult {
        self.send(Msg::SetDirection(id, direction))
    }
    fn mark_add_track(&mut self, id: TransceiverId) -> WebRtcResult {
        self.send(Msg::FromAddTrack(id))
    }
    fn stop_transceiver(&mut self, id: TransceiverId) -> WebRtcResult {
        self.send(Msg::Stop(id))
    }
    fn replace_track(
        &mut self,
        id: TransceiverId,
        track: Option<MediaStreamId>,
        cb: ResultCallback<()>,
    ) -> WebRtcResult {
        self.send(Msg::ReplaceTrack(id, track, cb))
    }
    fn get_stats(&mut self, cb: Box<dyn FnOnce(Vec<RtpStats>) + Send + 'static>) -> WebRtcResult {
        self.send(Msg::Stats(cb))
    }
    fn set_description(
        &mut self,
        which: DescriptionType,
        desc: SessionDescription,
        cb: ResultCallback<()>,
    ) -> WebRtcResult {
        self.send(Msg::SetDescription(which, desc, cb))
    }
    fn create_description(
        &mut self,
        ty: SdpType,
        cb: ResultCallback<SessionDescription>,
    ) -> WebRtcResult {
        self.send(Msg::Create(ty, cb))
    }
}

// ---------- the peer (its own thread) ----------

/// Mono f32 at any rate in, 48 kHz out (linear; voice).
struct ToOpusRate {
    in_rate: u32,
    channels: usize,
    pos: f64,
    prev: f32,
    scratch: Vec<f32>,
}

impl ToOpusRate {
    fn new(format: AudioFormat) -> Self {
        ToOpusRate {
            in_rate: format.sample_rate.max(1),
            channels: format.channels.max(1) as usize,
            pos: 0.,
            prev: 0.,
            scratch: Vec::new(),
        }
    }

    /// Read what the reader has, append 48 kHz mono samples to `out`.
    fn pull(&mut self, reader: &mut AudioReader, out: &mut Vec<f32>) {
        let n = reader.buffered();
        if n == 0 {
            return;
        }
        self.scratch.resize(n, 0.);
        let got = reader.read(&mut self.scratch);
        let ch = self.channels;
        let mono = self.scratch[..got]
            .chunks_exact(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32);
        if self.in_rate == RATE {
            out.extend(mono);
            return;
        }
        let step = self.in_rate as f64 / RATE as f64;
        for s in mono {
            // Output samples between prev (at -1) and s (at 0).
            while self.pos < 1. {
                out.push(self.prev + (s - self.prev) * self.pos as f32);
                self.pos += step;
            }
            self.pos -= 1.;
            self.prev = s;
        }
    }
}

struct SendSide {
    track: MediaStreamId,
    reader: AudioReader,
    rate: ToOpusRate,
    pcm: Vec<f32>,
}

impl SendSide {
    fn new(track: MediaStreamId) -> Option<SendSide> {
        let reader = live::subscribe_audio(&track)?;
        let rate = ToOpusRate::new(reader.format());
        Some(SendSide {
            track,
            reader,
            rate,
            pcm: Vec::with_capacity(FRAME * 4),
        })
    }
}

struct Tr {
    id: TransceiverId,
    kind: MediaStreamType,
    direction: RtpDirection,
    /// The mid in the session (after the description that made it was applied), or the one in
    /// our pending offer.
    mid: Option<Mid>,
    negotiated: bool,
    current: Option<RtpDirection>,
    stop_requested: bool,
    stopped: bool,
    added_by_remote: bool,
    /// Made by addTrack (not addTransceiver): a remote offer may associate it.
    from_add_track: bool,
    send: Option<SendSide>,
    encoder: Option<OpusEncoder>,
    samples_sent: u64,
    recv: AudioSource,
    recv_track: MediaStreamId,
    decoder: Option<OpusDecoder>,
    receiving: bool,
    last_packet: Option<Instant>,
    bytes_in: u64,
    packets_in: u64,
    lost_in: i64,
    level_in: f64,
    bytes_out: u64,
    packets_out: u64,
}

impl Tr {
    fn new(
        id: TransceiverId,
        kind: MediaStreamType,
        direction: RtpDirection,
        recv: AudioSource,
        recv_track: MediaStreamId,
    ) -> Tr {
        Tr {
            id,
            kind,
            direction,
            mid: None,
            negotiated: false,
            current: None,
            stop_requested: false,
            stopped: false,
            added_by_remote: false,
            from_add_track: false,
            send: None,
            encoder: None,
            samples_sent: 0,
            recv,
            recv_track,
            decoder: None,
            receiving: false,
            last_packet: None,
            bytes_in: 0,
            packets_in: 0,
            lost_in: 0,
            level_in: 0.,
            bytes_out: 0,
            packets_out: 0,
        }
    }

    fn state(&self, fire_track: bool) -> TransceiverState {
        TransceiverState {
            id: self.id,
            mid: self.mid.map(|m| m.to_string()),
            kind: self.kind,
            direction: if self.stopped {
                RtpDirection::Stopped
            } else {
                self.direction
            },
            current_direction: if self.stopped {
                Some(RtpDirection::Stopped)
            } else {
                self.current
            },
            receiver_track: self.recv_track,
            added_by_remote: self.added_by_remote,
            fire_track,
        }
    }
}

fn to_str0m(d: RtpDirection) -> Direction {
    match d {
        RtpDirection::SendRecv => Direction::SendRecv,
        RtpDirection::SendOnly => Direction::SendOnly,
        RtpDirection::RecvOnly => Direction::RecvOnly,
        RtpDirection::Inactive | RtpDirection::Stopped => Direction::Inactive,
    }
}

fn from_str0m(d: Direction) -> RtpDirection {
    match d {
        Direction::SendRecv => RtpDirection::SendRecv,
        Direction::SendOnly => RtpDirection::SendOnly,
        Direction::RecvOnly => RtpDirection::RecvOnly,
        Direction::Inactive => RtpDirection::Inactive,
    }
}

fn receives(d: Option<RtpDirection>) -> bool {
    matches!(d, Some(RtpDirection::SendRecv | RtpDirection::RecvOnly))
}

fn sends(d: Option<RtpDirection>) -> bool {
    matches!(d, Some(RtpDirection::SendRecv | RtpDirection::SendOnly))
}

/// RTCDataChannelInit as str0m's channel config (maxRetransmits wins over maxPacketLifeTime: the
/// spec makes both an error, which the DOM checks).
fn channel_config(init: &DataChannelInit) -> ChannelConfig {
    ChannelConfig {
        label: init.label.clone(),
        ordered: init.ordered,
        reliability: match (init.max_retransmits, init.max_packet_life_time) {
            (Some(retransmits), _) => Reliability::MaxRetransmits { retransmits },
            (None, Some(lifetime)) => Reliability::MaxPacketLifetime { lifetime },
            (None, None) => Reliability::Reliable,
        },
        negotiated: if init.negotiated { init.id } else { None },
        protocol: init.protocol.clone(),
    }
}

/// A remote channel's parameters for the DOM (ondatachannel's channel).
fn init_from_config(c: &ChannelConfig, stream_id: Option<u16>) -> DataChannelInit {
    let (max_retransmits, max_packet_life_time) = match c.reliability {
        Reliability::Reliable => (None, None),
        Reliability::MaxRetransmits { retransmits } => (Some(retransmits), None),
        Reliability::MaxPacketLifetime { lifetime } => (None, Some(lifetime)),
    };
    DataChannelInit {
        label: c.label.clone(),
        ordered: c.ordered,
        max_packet_life_time,
        max_retransmits,
        protocol: c.protocol.clone(),
        negotiated: c.negotiated.is_some(),
        id: c.negotiated.or(stream_id),
    }
}

/// One data channel: the DOM's id and, once str0m has it, str0m's.
struct Chan {
    dc: DataChannelId,
    cid: Option<ChannelId>,
    config: ChannelConfig,
    open: bool,
    /// Writes SCTP had no room for yet (sent first, in order, as it drains).
    queued: std::collections::VecDeque<(bool, Vec<u8>)>,
    /// The bufferedAmount the DOM was last told.
    reported: usize,
    /// Bytes taken from send() in all, and the total the DOM was last told.
    accepted: u64,
    reported_accepted: u64,
}

/// What both allow: sending only if both send, receiving only if both receive.
fn intersect(a: Direction, b: Direction) -> Direction {
    match (
        a.is_sending() && b.is_sending(),
        a.is_receiving() && b.is_receiving(),
    ) {
        (true, true) => Direction::SendRecv,
        (true, false) => Direction::SendOnly,
        (false, true) => Direction::RecvOnly,
        (false, false) => Direction::Inactive,
    }
}

/// The mids of a description's m-lines (a=mid:), in order.
fn offer_mids(sdp: &str) -> Vec<Mid> {
    sdp.lines()
        .filter_map(|l| l.trim_end().strip_prefix("a=mid:"))
        .map(|m| Mid::from(m.trim()))
        .collect()
}

/// The description with each listed m-line's direction attribute set (by its a=mid:).
fn set_sdp_directions(sdp: &str, dirs: &[(String, Direction)]) -> String {
    let attr = |d: Direction| match d {
        Direction::SendRecv => "a=sendrecv",
        Direction::SendOnly => "a=sendonly",
        Direction::RecvOnly => "a=recvonly",
        Direction::Inactive => "a=inactive",
    };
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = sdp.split(eol).collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with("m=") {
            out.push(lines[i].to_owned());
            i += 1;
            continue;
        }
        let end = (i + 1..lines.len())
            .find(|&j| lines[j].starts_with("m="))
            .unwrap_or(lines.len());
        let sec = &lines[i..end];
        let mid = sec.iter().find_map(|l| l.strip_prefix("a=mid:"));
        let want = mid.and_then(|m| dirs.iter().find(|(x, _)| x == m.trim()).map(|(_, d)| *d));
        let is_dir = |l: &str| matches!(l, "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive");
        match want {
            Some(d) if sec.iter().any(|l| is_dir(l)) => {
                out.extend(sec.iter().map(|l| if is_dir(l) { attr(d).to_owned() } else { (*l).to_owned() }))
            },
            Some(d) => {
                // No direction line (sendrecv by default): add one after the m= line.
                out.push(sec[0].to_owned());
                out.push(attr(d).to_owned());
                out.extend(sec[1..].iter().map(|l| (*l).to_owned()));
            },
            None => out.extend(sec.iter().map(|l| (*l).to_owned())),
        }
        i = end;
    }
    out.join(eol)
}

/// A remote track's source: decoded Opus, 48 kHz mono.
fn remote_source() -> (MediaStreamId, AudioSource) {
    let (id, src) = live::create_audio_source(
        AudioFormat {
            sample_rate: RATE,
            channels: 1,
        },
        "remote audio",
    );
    // Remote tracks start muted until media arrives (webrtc-pc: receiver tracks).
    src.set_muted(true);
    (id, src)
}

/// The host addresses to gather: the default route's address (found without sending anything),
/// and loopback when there is none or PARTII_WEBRTC_LOOPBACK=1 (local tests).
/// PARTII_WEBRTC_BIND=<ip> gathers that address only (a farm test binds 127.0.0.1).
fn host_addresses() -> Vec<IpAddr> {
    if let Some(ip) = std::env::var("PARTII_WEBRTC_BIND")
        .ok()
        .and_then(|v| v.parse::<IpAddr>().ok())
    {
        return vec![ip];
    }
    let mut v = vec![];
    if let Ok(s) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) &&
        s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok() &&
        let Ok(a) = s.local_addr() &&
        !a.ip().is_unspecified()
    {
        v.push(a.ip());
    }
    if v.is_empty() || std::env::var("PARTII_WEBRTC_LOOPBACK").is_ok_and(|x| x == "1") {
        v.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    v
}

/// Bind a UDP socket on `ip`: any port, or the first free one of PARTII_WEBRTC_PORTS=<lo>-<hi>
/// (a farm job's port block).
fn bind_udp(ip: IpAddr) -> Option<UdpSocket> {
    let range = std::env::var("PARTII_WEBRTC_PORTS").ok().and_then(|v| {
        let (a, b) = v.split_once('-')?;
        Some((a.parse::<u16>().ok()?, b.parse::<u16>().ok()?))
    });
    match range {
        // Every pinned port taken (another job sharing the block): an ephemeral one rather than none.
        // Start one past the last port used, so a new connection (a rejoin) doesn't take the 5-tuple
        // its predecessor just had (an SFU may still route that to the old session), as browsers'
        // random ports don't either.
        Some((lo, hi)) if lo <= hi => {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = u32::from(hi - lo) + 1;
            let start = NEXT.fetch_add(1, Ordering::Relaxed) % n;
            (0..n)
                .map(|k| lo + ((start + k) % n) as u16)
                .find_map(|p| UdpSocket::bind((ip, p)).ok())
                .or_else(|| {
                    rtc_dbg!("PARTII_WEBRTC_PORTS {lo}-{hi} all taken: an ephemeral port");
                    UdpSocket::bind((ip, 0)).ok()
                })
        },
        Some(_) => UdpSocket::bind((ip, 0)).ok(),
        None => UdpSocket::bind((ip, 0)).ok(),
    }
}

/// Server-reflexive gathering (one STUN binding request per IPv4 host socket).
#[derive(Default)]
struct Stun {
    /// Outstanding transactions: id and the host socket (base) it went from.
    txs: Vec<([u8; 12], SocketAddr)>,
    server: Option<SocketAddr>,
    sent_at: Option<Instant>,
    retried: bool,
    /// A server was configured and gathering isn't over yet.
    active: bool,
    /// setLocalDescription happened while gathering: "complete" goes out when it's over.
    complete_pending: bool,
}

/// How long server-reflexive gathering may hold "complete" back.
const STUN_WAIT: Duration = Duration::from_millis(1500);

const STUN_MAGIC: u32 = 0x2112_A442;

/// XOR-MAPPED-ADDRESS (or MAPPED-ADDRESS) of a STUN binding success response.
fn stun_mapped_address(m: &[u8]) -> Option<SocketAddr> {
    let len = u16::from_be_bytes([*m.get(2)?, *m.get(3)?]) as usize;
    let body = m.get(20..20 + len)?;
    let mut p = 0;
    let mut plain = None;
    while p + 4 <= body.len() {
        let t = u16::from_be_bytes([body[p], body[p + 1]]);
        let l = u16::from_be_bytes([body[p + 2], body[p + 3]]) as usize;
        let v = body.get(p + 4..p + 4 + l)?;
        if (t == 0x0020 || t == 0x0001) && l >= 8 && v[1] == 0x01 {
            let mut port = u16::from_be_bytes([v[2], v[3]]);
            let mut ip = [v[4], v[5], v[6], v[7]];
            if t == 0x0020 {
                port ^= (STUN_MAGIC >> 16) as u16;
                for (b, k) in ip.iter_mut().zip(STUN_MAGIC.to_be_bytes()) {
                    *b ^= k;
                }
                return Some(SocketAddr::from((ip, port)));
            }
            plain = Some(SocketAddr::from((ip, port)));
        }
        p += 4 + l.div_ceil(4) * 4;
    }
    plain
}

/// A remote description without its `.local` candidate lines (str0m can't parse a name), and
/// those lines (resolved and added after the description).
fn split_mdns_candidates(sdp: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(sdp.len());
    let mut named = vec![];
    for line in sdp.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if let Some(c) = body.strip_prefix("a=") &&
            c.starts_with("candidate:") &&
            c.split_ascii_whitespace().nth(4).is_some_and(crate::mdns::is_mdns_name)
        {
            named.push(c.to_owned());
            continue;
        }
        out.push_str(line);
    }
    (out, named)
}

/// [`Peer::scrub_sdp`] with the host addresses and their names given (tests call it directly).
fn scrub_sdp_with(sdp: &str, hosts: &[(IpAddr, Option<&str>)]) -> String {
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let end = &line[body.len()..];
        let Some(c) = body.strip_prefix("a=").filter(|c| c.starts_with("candidate:")) else {
            out.push_str(line);
            continue;
        };
        let mut t: Vec<String> = c.split_ascii_whitespace().map(str::to_owned).collect();
        if t.len() < 8 {
            continue;
        }
        let addr = t[4].parse::<IpAddr>().ok();
        let kind = t[7].to_ascii_lowercase();
        if kind == "host" {
            // Our host address: its name, or nothing. Any other raw host address: nothing.
            match addr.and_then(|a| hosts.iter().find(|(ip, _)| *ip == a)) {
                Some((_, Some(name))) => t[4] = (*name).to_owned(),
                _ => continue,
            }
        } else {
            if addr.is_some_and(|a| hosts.iter().any(|(ip, _)| *ip == a)) {
                continue;
            }
            // The related address (the host one, for srflx) is never shown.
            if let Some(i) = t.iter().position(|x| x == "raddr") &&
                i + 3 < t.len() &&
                t[i + 2] == "rport"
            {
                t[i + 1] = "0.0.0.0".to_owned();
                t[i + 3] = "0".to_owned();
            }
        }
        out.push_str("a=");
        out.push_str(&t.join(" "));
        out.push_str(end);
    }
    out
}

struct Peer {
    rtc: Rtc,
    signaller: Box<dyn WebRtcSignaller>,
    controller: WebRtcController,
    /// This peer's own channel (results of work done off its thread come back here).
    tx: Sender<Msg>,
    sockets: Vec<(SocketAddr, UdpSocket)>,
    /// Candidate type ("host", "srflx", ...) by address, local and remote: getStats reports the
    /// selected pair's types (never its addresses). partii-net reads them for its network stats.
    local_types: Vec<(SocketAddr, &'static str)>,
    remote_types: Vec<(SocketAddr, &'static str)>,
    /// The selected pair from str0m's PeerStats: local, remote, current RTT.
    selected: Option<(SocketAddr, SocketAddr, Option<Duration>)>,
    /// The last accepted packet's (local, remote): the pair in use before the first PeerStats
    /// (partii-net reads getStats once, as its channel opens).
    last_pair: Option<(SocketAddr, SocketAddr)>,
    /// Each host address's published mDNS name; None: not published (fail closed).
    host_names: Vec<(IpAddr, Option<crate::mdns::Name>)>,
    stun: Stun,
    stop_sockets: Arc<AtomicBool>,
    trs: Vec<Tr>,
    chans: Vec<Chan>,
    next_dc: Arc<AtomicUsize>,
    /// An m=application is in the session (negotiated, or in our applied local offer): new
    /// channels go straight to str0m; before that, the next offer adds them.
    has_app: bool,
    /// Channels whose ids came from the pending offer (undone if it is replaced or rolled back).
    pending_chans: Vec<DataChannelId>,
    pending: Option<(SdpPendingOffer, Vec<(TransceiverId, Mid)>)>,
    last_local: Option<SessionDescription>,
    answer: Option<String>,
    /// The remote offer's mids with the direction the offer allows us (its own, inverted): the
    /// answer's direction for each is that intersected with the transceiver's direction, worked
    /// out again at createAnswer and setLocalDescription so direction/replaceTrack/addTrack after
    /// setRemoteDescription count, as in browsers.
    offered: Vec<(Mid, Direction)>,
    /// G7: warned once that a remote description gave str0m no candidate (ICE can't pair).
    warned_no_remote_candidates: bool,
    signaling: SignalingState,
    pc_state: PeerConnectionState,
    ice_connected: bool,
    dtls_connected: bool,
    disconnected_at: Option<Instant>,
    closed: bool,
    encoded: Vec<u8>,
    decoded: Vec<f32>,
    /// rtc_dbg counters: datagrams received, accepted by str0m, sent, send errors.
    n_in: u64,
    n_accepted: u64,
    n_out: u64,
    n_send_err: u64,
    last_dbg: Instant,
}

impl Peer {
    /// Once per call, at warn: a remote description str0m found no candidate in (no trickle here, so
    /// ICE has nothing to pair and sends no binding request). Shows the drop that G7 hit silently.
    fn warn_no_remote_candidates(&mut self, sdp: &str, found: usize, what: &str) {
        if found == 0 && !self.warned_no_remote_candidates {
            self.warned_no_remote_candidates = true;
            warn!(
                "webrtc: remote {what} gave no ICE candidate ({} a=candidate lines in it): ICE has nothing to pair unless candidates are trickled",
                crate::sdp_norm::candidate_lines(sdp)
            );
        }
    }

    fn new(
        signaller: Box<dyn WebRtcSignaller>,
        controller: WebRtcController,
        tx: Sender<Msg>,
        next_dc: Arc<AtomicUsize>,
    ) -> Peer {
        let rtc = RtcConfig::new()
            .clear_codecs()
            .enable_opus(true, false)
            // PeerStats (the selected candidate pair) for getStats.
            .set_stats_interval(Some(Duration::from_secs(1)))
            .build(Instant::now());
        let mut peer = Peer {
            rtc,
            signaller,
            controller,
            tx: tx.clone(),
            sockets: vec![],
            local_types: vec![],
            remote_types: vec![],
            selected: None,
            last_pair: None,
            host_names: vec![],
            stun: Stun::default(),
            stop_sockets: Arc::new(AtomicBool::new(false)),
            trs: vec![],
            chans: vec![],
            next_dc,
            has_app: false,
            pending_chans: vec![],
            pending: None,
            last_local: None,
            answer: None,
            offered: vec![],
            warned_no_remote_candidates: false,
            signaling: SignalingState::Stable,
            pc_state: PeerConnectionState::New,
            ice_connected: false,
            dtls_connected: false,
            disconnected_at: None,
            closed: false,
            encoded: vec![0; 1500],
            decoded: vec![0.; 5760],
            n_in: 0,
            n_accepted: 0,
            n_out: 0,
            n_send_err: 0,
            last_dbg: Instant::now(),
        };
        for ip in host_addresses() {
            let Some(sock) = bind_udp(ip) else {
                continue;
            };
            let Ok(addr) = sock.local_addr() else {
                continue;
            };
            let Ok(reader) = sock.try_clone() else {
                continue;
            };
            let Ok(c) = Candidate::host(addr, "udp") else {
                rtc_dbg!("local candidate {addr} refused by Candidate::host");
                continue;
            };
            let added = peer.rtc.add_local_candidate(c).is_some();
            peer.local_types.push((addr, "host"));
            let name = crate::mdns::register(addr.ip());
            rtc_dbg!(
                "local candidate {addr} (added: {added}) published as {}",
                name.as_ref().map_or("nothing (no mDNS)", |n| n.as_str())
            );
            if !peer.host_names.iter().any(|(ip, _)| *ip == addr.ip()) {
                peer.host_names.push((addr.ip(), name));
            }
            peer.drain();
            let _ = reader.set_read_timeout(Some(Duration::from_millis(250)));
            let tx = tx.clone();
            let stop = peer.stop_sockets.clone();
            let _ = thread::Builder::new()
                .name("PartiiRtcUdp".to_owned())
                .spawn(move || {
                    let mut buf = vec![0u8; 2000];
                    while !stop.load(Ordering::Relaxed) {
                        match reader.recv_from(&mut buf) {
                            Ok((n, source)) => {
                                let m = Msg::Packet {
                                    data: buf[..n].to_vec(),
                                    source,
                                    destination: addr,
                                    at: Instant::now(),
                                };
                                if tx.send(m).is_err() {
                                    break;
                                }
                            },
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {},
                            Err(_) => thread::sleep(Duration::from_millis(5)),
                        }
                    }
                });
            peer.sockets.push((addr, sock));
        }
        if peer.sockets.is_empty() {
            rtc_dbg!("no UDP socket could be bound (PARTII_WEBRTC_PORTS {:?})", std::env::var("PARTII_WEBRTC_PORTS").ok());
            warn!("webrtc: no UDP socket could be bound");
        }
        peer
    }

    fn run(mut self, rx: mpsc::Receiver<Msg>) {
        let mut next = Instant::now();
        loop {
            // Wake at str0m's deadline, or every 10 ms to move audio.
            let wait = next
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            match rx.recv_timeout(wait) {
                Ok(Msg::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {},
            }
            if self.closed {
                break;
            }
            let now = Instant::now();
            if now >= next {
                if let Err(e) = self.rtc.handle_input(Input::Timeout(now)) {
                    warn!("webrtc: timeout input: {e:?}");
                }
            }
            next = self.drain();
            self.send_audio();
            self.flush_channels();
            self.report_buffered();
            self.check_liveness();
            if rtc_debug() && now.duration_since(self.last_dbg) >= Duration::from_secs(2) {
                self.last_dbg = now;
                rtc_dbg!(
                    "packets in {} (accepted {}) out {} send errors {}; ice {} dtls {} pc {:?} alive {}",
                    self.n_in,
                    self.n_accepted,
                    self.n_out,
                    self.n_send_err,
                    self.ice_connected,
                    self.dtls_connected,
                    self.pc_state,
                    self.rtc.is_alive()
                );
            }
        }
        self.close();
    }

    /// Drain str0m's output to its next timeout: send packets, handle events.
    fn drain(&mut self) -> Instant {
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => return t,
                Ok(Output::Transmit(t)) => {
                    let sock = self
                        .sockets
                        .iter()
                        .find(|(a, _)| *a == t.source)
                        .or(self.sockets.first());
                    if let Some((_, s)) = sock {
                        match s.send_to(&t.contents, t.destination) {
                            Ok(_) => self.n_out += 1,
                            Err(e) => {
                                if self.n_send_err == 0 {
                                    rtc_dbg!("send {} -> {}: {e}", t.source, t.destination);
                                }
                                self.n_send_err += 1;
                            },
                        }
                    } else {
                        self.n_send_err += 1;
                    }
                },
                Ok(Output::Event(e)) => self.event(e),
                Err(e) => {
                    rtc_dbg!("poll_output error: {e:?} (alive {})", self.rtc.is_alive());
                    warn!("webrtc: {e:?}");
                    return Instant::now() + Duration::from_millis(50);
                },
            }
        }
    }

    fn event(&mut self, e: Event) {
        match e {
            Event::IceConnectionStateChange(s) => {
                use str0m::IceConnectionState as S;
                let ice = match s {
                    S::New => IceConnectionState::New,
                    S::Checking => IceConnectionState::Checking,
                    S::Connected => IceConnectionState::Connected,
                    S::Completed => IceConnectionState::Completed,
                    S::Disconnected => IceConnectionState::Disconnected,
                };
                rtc_dbg!("ice state {s:?}");
                self.ice_connected = matches!(s, S::Connected | S::Completed);
                self.disconnected_at = (s == S::Disconnected).then(Instant::now);
                self.signaller.update_ice_connection_state(ice);
                self.update_pc_state();
            },
            Event::Connected => {
                rtc_dbg!("dtls connected");
                self.dtls_connected = true;
                self.update_pc_state();
            },
            // str0m tells of a remote m-line only once SRTP is up; we associate them when the
            // offer is applied (associate_remote_media), so this is a no-op for those.
            Event::MediaAdded(m) => self.associate_remote_media(m.mid, m.kind),
            Event::MediaData(d) => {
                let decoded = &mut self.decoded;
                let Some(t) = self.trs.iter_mut().find(|t| t.mid == Some(d.mid)) else {
                    return;
                };
                if t.kind != MediaStreamType::Audio {
                    return;
                }
                if t.decoder.is_none() {
                    t.decoder = OpusDecoder::new();
                }
                let Some(dec) = t.decoder.as_mut() else {
                    return;
                };
                t.bytes_in += d.data.len() as u64;
                t.packets_in += 1;
                t.last_packet = Some(Instant::now());
                if !d.contiguous && t.packets_in > 1 {
                    t.lost_in += 1;
                    let n = dec.decode(None, decoded);
                    t.recv.push(&decoded[..n], Instant::now());
                }
                let n = dec.decode(Some(&d.data[..]), decoded);
                if n > 0 {
                    let pcm = &decoded[..n];
                    let rms = (pcm.iter().map(|v| v * v).sum::<f32>() / n as f32).sqrt();
                    t.level_in = rms as f64;
                    t.recv.push(pcm, d.network_time);
                }
            },
            Event::ChannelOpen(cid, label) => self.channel_open(cid, label),
            Event::ChannelData(d) => {
                if let Some(c) = self.chans.iter().find(|c| c.cid == Some(d.id)) {
                    let m = if d.binary {
                        DataChannelMessage::Binary(d.data)
                    } else {
                        DataChannelMessage::Text(String::from_utf8_lossy(&d.data).into_owned())
                    };
                    let dc = c.dc;
                    self.dc_event(dc, DataChannelEvent::OnMessage(m));
                }
            },
            Event::ChannelClose(cid) => {
                if let Some(i) = self.chans.iter().position(|c| c.cid == Some(cid)) {
                    let c = self.chans.remove(i);
                    rtc_dbg!("data channel {} ({}) closed", c.dc, c.config.label);
                    self.dc_event(c.dc, DataChannelEvent::StateChange(DataChannelState::Closed));
                    self.dc_event(c.dc, DataChannelEvent::Close);
                }
            },
            Event::ChannelBufferedAmountLow(_) => self.flush_channels(),
            Event::PeerStats(s) => {
                self.selected = s
                    .selected_candidate_pair
                    .map(|p| (p.local.addr, p.remote.addr, p.current_round_trip_time));
            },
            Event::Closed => {
                // The peer closed (DTLS close_notify, or the SCTP association went): every channel still
                // open fails with sctp-failure, then closes (webrtc-pc "transport closed with an error").
                rtc_dbg!("remote closed the connection ({} channels open)", self.chans.len());
                for c in std::mem::take(&mut self.chans) {
                    if c.open {
                        self.dc_event(
                            c.dc,
                            DataChannelEvent::Error(WebRtcError::Backend(
                                "sctp-failure: the peer closed the connection".into(),
                            )),
                        );
                    }
                    self.dc_event(c.dc, DataChannelEvent::StateChange(DataChannelState::Closed));
                    self.dc_event(c.dc, DataChannelEvent::Close);
                }
            },
            Event::MediaChanged(c) => {
                if let Some(t) = self.trs.iter_mut().find(|t| t.mid == Some(c.mid)) {
                    t.current = Some(from_str0m(c.direction));
                }
            },
            _ => {},
        }
    }

    fn dc_event(&self, dc: DataChannelId, e: DataChannelEvent) {
        self.signaller.on_data_channel_event(dc, e, &self.controller);
    }

    /// createDataChannel: straight to str0m when the session has an m=application, else the next
    /// offer carries it (negotiationneeded, as browsers do for the first channel).
    fn create_channel(&mut self, dc: DataChannelId, config: ChannelConfig) {
        if let Some(n) = config.negotiated {
            let taken = self.chans.iter().any(|c| c.config.negotiated == Some(n));
            if taken {
                self.dc_event(dc, DataChannelEvent::Error(WebRtcError::Backend(format!(
                    "OperationError: data channel id {n} is in use"
                ))));
                self.dc_event(dc, DataChannelEvent::StateChange(DataChannelState::Closed));
                self.dc_event(dc, DataChannelEvent::Close);
                return;
            }
        }
        let cid = self
            .has_app
            .then(|| self.rtc.direct_api().create_data_channel(config.clone()));
        rtc_dbg!("data channel {dc} ({}) created, str0m id {cid:?}", config.label);
        self.chans.push(Chan {
            dc,
            cid,
            config,
            open: false,
            queued: Default::default(),
            reported: 0,
            accepted: 0,
            reported_accepted: 0,
        });
        if cid.is_none() && self.chans.iter().filter(|c| c.cid.is_none()).count() == 1 {
            self.signaller.on_negotiation_needed(&self.controller);
        }
    }

    /// A channel opened: ours (by str0m id) or one the remote made (ondatachannel first).
    fn channel_open(&mut self, cid: ChannelId, label: String) {
        let dc = match self.chans.iter_mut().find(|c| c.cid == Some(cid)) {
            Some(c) => {
                c.open = true;
                c.dc
            },
            None => {
                let config = self
                    .rtc
                    .channel(cid)
                    .and_then(|c| c.config().cloned())
                    .unwrap_or(ChannelConfig {
                        label,
                        ..Default::default()
                    });
                let dc = self.next_dc.fetch_add(1, Ordering::Relaxed);
                let init = init_from_config(&config, None);
                self.chans.push(Chan {
                    dc,
                    cid: Some(cid),
                    config,
                    open: true,
                    queued: Default::default(),
                    reported: 0,
                    accepted: 0,
                    reported_accepted: 0,
                });
                self.dc_event(dc, DataChannelEvent::NewRemote(init));
                dc
            },
        };
        rtc_dbg!("data channel {dc} open (str0m id {cid:?})");
        self.dc_event(dc, DataChannelEvent::StateChange(DataChannelState::Open));
        self.dc_event(dc, DataChannelEvent::Open);
        self.flush_channels();
    }

    /// Queued writes, in order per channel, as far as SCTP takes them.
    fn flush_channels(&mut self) {
        for c in &mut self.chans {
            let Some(cid) = c.cid else { continue };
            while let Some((binary, data)) = c.queued.front() {
                let Some(mut ch) = self.rtc.channel(cid) else {
                    break;
                };
                match ch.write(*binary, data) {
                    Ok(true) => {
                        c.queued.pop_front();
                    },
                    Ok(false) => break,
                    Err(e) => {
                        warn!("webrtc: data channel {} write: {e:?}", c.dc);
                        c.queued.pop_front();
                    },
                }
            }
        }
    }

    /// bufferedAmount for each open channel whose amount changed (queued here + in SCTP).
    fn report_buffered(&mut self) {
        let mut out = vec![];
        for c in &mut self.chans {
            let sctp = c
                .cid
                .filter(|_| c.open)
                .and_then(|cid| self.rtc.channel(cid))
                .map_or(0, |mut ch| ch.buffered_amount());
            let n = sctp + c.queued.iter().map(|(_, d)| d.len()).sum::<usize>();
            if n != c.reported || c.accepted != c.reported_accepted {
                c.reported = n;
                c.reported_accepted = c.accepted;
                out.push((c.dc, n, c.accepted));
            }
        }
        for (dc, queued, accepted) in out {
            self.dc_event(dc, DataChannelEvent::BufferedAmount { queued, accepted });
        }
    }

    /// The pending offer that gave these channels their str0m ids is gone: the next offer adds them.
    fn undo_pending_chans(&mut self) {
        for dc in std::mem::take(&mut self.pending_chans) {
            if let Some(c) = self.chans.iter_mut().find(|c| c.dc == dc) {
                c.cid = None;
            }
        }
    }

    /// The session now has an m=application: channels made before it get their str0m ids.
    fn app_ready(&mut self) {
        if self.has_app {
            return;
        }
        self.has_app = true;
        for c in &mut self.chans {
            if c.cid.is_none() {
                c.cid = Some(self.rtc.direct_api().create_data_channel(c.config.clone()));
            }
        }
    }

    /// A remote m-line gets its transceiver: an addTrack one of its kind with no mid yet
    /// (webrtc-pc; Chrome and Firefox do the same), else a new recvonly one. Done when the remote
    /// offer is applied, so the answer, currentDirection and ontrack see it at once: waiting for
    /// str0m's MediaAdded (only after DTLS) left a transceiver with no current direction, which
    /// never sent.
    fn associate_remote_media(&mut self, mid: Mid, kind: MediaKind) {
        if self.trs.iter().any(|t| t.mid == Some(mid)) {
            return;
        }
        if kind != MediaKind::Audio {
            warn!("webrtc: remote {kind:?} m-line {mid} not supported");
        }
        let kind = if kind == MediaKind::Audio {
            MediaStreamType::Audio
        } else {
            MediaStreamType::Video
        };
        if let Some(t) = self.trs.iter_mut().find(|t| {
            t.from_add_track &&
                t.mid.is_none() &&
                !t.negotiated &&
                !t.stopped &&
                !t.stop_requested &&
                t.kind == kind
        }) {
            rtc_dbg!("m-line {mid}: addTrack transceiver {}", t.id.0);
            t.mid = Some(mid);
            t.negotiated = true;
            return;
        }
        let (track, src) = remote_source();
        let mut t = Tr::new(TransceiverId::new(), kind, RtpDirection::RecvOnly, src, track);
        rtc_dbg!("m-line {mid}: new recvonly transceiver {}", t.id.0);
        t.mid = Some(mid);
        t.negotiated = true;
        t.added_by_remote = true;
        self.trs.push(t);
    }

    fn update_pc_state(&mut self) {
        let s = if self.closed {
            PeerConnectionState::Closed
        } else if self.ice_connected && self.dtls_connected {
            PeerConnectionState::Connected
        } else if self.disconnected_at.is_some() && self.dtls_connected {
            PeerConnectionState::Disconnected
        } else if self.pc_state == PeerConnectionState::New && !self.ice_connected {
            if self.has_app || self.trs.iter().any(|t| t.negotiated) {
                PeerConnectionState::Connecting
            } else {
                PeerConnectionState::New
            }
        } else if !self.ice_connected || !self.dtls_connected {
            PeerConnectionState::Connecting
        } else {
            self.pc_state
        };
        if s != self.pc_state {
            self.pc_state = s;
            self.signaller.update_connection_state(s);
        }
    }

    /// Disconnected for 15 s, or str0m gave up: failed. Receivers with no packets for 1 s mute.
    fn check_liveness(&mut self) {
        let now = Instant::now();
        self.stun_tick(now);
        if self.pc_state != PeerConnectionState::Failed
            && (self
                .disconnected_at
                .is_some_and(|t| now - t > Duration::from_secs(15))
                || !self.rtc.is_alive())
        {
            self.pc_state = PeerConnectionState::Failed;
            self.signaller
                .update_connection_state(PeerConnectionState::Failed);
            self.signaller
                .update_ice_connection_state(IceConnectionState::Failed);
        }
        for t in &mut self.trs {
            let live = t
                .last_packet
                .is_some_and(|p| now - p < Duration::from_secs(1));
            if live != t.receiving {
                t.receiving = live;
                t.recv.set_muted(!live);
            }
        }
    }

    /// Move audio: read every sender's track, then send whole 20 ms frames (one per sender per
    /// pass, each write drained before the next, as str0m requires).
    fn send_audio(&mut self) {
        let connected = self.pc_state == PeerConnectionState::Connected;
        for t in &mut self.trs {
            let Some(side) = t.send.as_mut() else {
                continue;
            };
            side.rate.pull(&mut side.reader, &mut side.pcm);
            if !(connected && t.negotiated && !t.stopped && sends(t.current)) {
                side.pcm.clear();
                continue;
            }
            // Keep at most 100 ms queued: a late thread drops the oldest, it doesn't drift.
            if side.pcm.len() > FRAME * 5 {
                let n = side.pcm.len() - FRAME * 2;
                side.pcm.drain(..n);
            }
            if t.encoder.is_none() {
                t.encoder = OpusEncoder::new();
            }
        }
        for _ in 0..5 {
            if !self
                .trs
                .iter()
                .any(|t| t.send.as_ref().is_some_and(|s| s.pcm.len() >= FRAME))
            {
                break;
            }
            self.send_audio_once();
        }
    }

    fn send_audio_once(&mut self) {
        let connected = self.pc_state == PeerConnectionState::Connected;
        let mut frame = [0f32; FRAME];
        for i in 0..self.trs.len() {
            let t = &mut self.trs[i];
            let Some(side) = t.send.as_mut() else {
                continue;
            };
            if !(connected && t.negotiated && !t.stopped && sends(t.current))
                || side.pcm.len() < FRAME
            {
                continue;
            }
            let Some(mid) = t.mid else { continue };
            frame.copy_from_slice(&side.pcm[..FRAME]);
            side.pcm.drain(..FRAME);
            let Some(enc) = t.encoder.as_mut() else {
                continue;
            };
            let Some(n) = enc.encode(&frame, &mut self.encoded) else {
                continue;
            };
            let time = MediaTime::new(t.samples_sent, Frequency::FORTY_EIGHT_KHZ);
            t.samples_sent += FRAME as u64;
            let Some(writer) = self.rtc.writer(mid) else {
                continue;
            };
            let Some(pt) = writer.payload_params().next().map(|p| p.pt()) else {
                continue;
            };
            if writer
                .write(pt, Instant::now(), time, self.encoded[..n].to_vec())
                .is_ok()
            {
                t.bytes_out += n as u64;
                t.packets_out += 1;
            }
            self.drain();
        }
    }

    fn report(&self, fire: &[TransceiverId]) {
        let v = self
            .trs
            .iter()
            .map(|t| t.state(fire.contains(&t.id)))
            .collect();
        self.signaller.on_transceivers(v);
    }

    fn set_signaling(&mut self, s: SignalingState) {
        if s != self.signaling {
            self.signaling = s;
            self.signaller.update_signaling_state(s);
        }
    }

    /// Current directions from the session, and the transceivers that start receiving now.
    fn refresh_directions(&mut self) -> Vec<TransceiverId> {
        let mut fire = vec![];
        for t in &mut self.trs {
            let Some(mid) = t.mid else { continue };
            if !t.negotiated {
                continue;
            }
            let Some(m) = self.rtc.media(mid) else {
                continue;
            };
            let was = t.current;
            if m.stopped() {
                t.stopped = true;
                t.current = Some(RtpDirection::Stopped);
                t.recv.end();
                continue;
            }
            t.current = Some(from_str0m(m.direction()));
            if receives(t.current) && !receives(was) {
                fire.push(t.id);
            }
        }
        fire
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Packet {
                data,
                source,
                destination,
                at,
            } => {
                if self.stun_response(&data, source, destination) {
                    return;
                }
                let Ok(contents) = data.as_slice().try_into() else {
                    return;
                };
                let input = Input::Receive(
                    at,
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination,
                        contents,
                    },
                );
                self.n_in += 1;
                if self.rtc.accepts(&input) {
                    self.n_accepted += 1;
                    self.last_pair = Some((destination, source));
                    if let Err(e) = self.rtc.handle_input(input) {
                        rtc_dbg!("input from {source}: {e:?}");
                        debug!("webrtc: input: {e:?}");
                    }
                } else if self.n_in - self.n_accepted <= 3 {
                    rtc_dbg!("not accepted: {} bytes from {source} to {destination}", data.len());
                }
            },
            Msg::Create(ty, cb) => {
                let r = if ty == SdpType::Offer {
                    self.create_offer()
                } else {
                    self.make_answer()
                        .map(|sdp| SessionDescription {
                            type_: SdpType::Answer,
                            sdp,
                        })
                        .ok_or_else(|| "createAnswer needs a remote offer".to_owned())
                };
                cb(r);
            },
            Msg::SetDescription(which, desc, cb) => {
                let r = self.set_description(which, desc);
                self.update_pc_state();
                cb(r);
            },
            Msg::AddTransceiver(id, kind, direction, send, receiver, recv_track) => {
                receiver.set_muted(true);
                let mut t = Tr::new(id, kind, direction, receiver, recv_track);
                if kind == MediaStreamType::Audio {
                    t.send = send.and_then(SendSide::new);
                }
                self.trs.push(t);
            },
            Msg::SetDirection(id, d) => {
                if let Some(t) = self.trs.iter_mut().find(|t| t.id == id) {
                    t.direction = d;
                }
            },
            Msg::FromAddTrack(id) => {
                if let Some(t) = self.trs.iter_mut().find(|t| t.id == id) {
                    t.from_add_track = true;
                }
            },
            Msg::Stop(id) => {
                if let Some(t) = self.trs.iter_mut().find(|t| t.id == id) {
                    t.stop_requested = true;
                    t.send = None;
                    t.recv.end();
                    if !t.negotiated {
                        t.stopped = true;
                    }
                }
            },
            Msg::ReplaceTrack(id, track, cb) => {
                let Some(t) = self.trs.iter_mut().find(|t| t.id == id) else {
                    return cb(Err("unknown transceiver".into()));
                };
                if t.stopped {
                    return cb(Err("InvalidStateError: the transceiver is stopped".into()));
                }
                match track {
                    None => {
                        t.send = None;
                        cb(Ok(()))
                    },
                    Some(track) => match SendSide::new(track) {
                        Some(mut side) => {
                            // Keep the stream continuous: the timestamps go on from the old track.
                            if let Some(old) = t.send.take() {
                                side.pcm = old.pcm;
                            }
                            t.send = Some(side);
                            cb(Ok(()))
                        },
                        None => cb(Err("not a live audio track".into())),
                    },
                }
            },
            Msg::Stats(cb) => cb(self.stats()),
            Msg::AddStream(id) => {
                // Legacy addStream: a sendrecv transceiver for the track.
                let (track, src) = remote_source();
                let mut t = Tr::new(
                    TransceiverId::new(),
                    MediaStreamType::Audio,
                    RtpDirection::SendRecv,
                    src,
                    track,
                );
                t.send = SendSide::new(id);
                self.trs.push(t);
                self.signaller.on_negotiation_needed(&self.controller);
            },
            Msg::AddCandidate(line) => self.add_remote_candidate(&line),
            Msg::Stun(url) => self.start_stun(&url),
            Msg::StunServer(addr) => {
                self.stun.server = Some(addr);
                self.send_stun();
            },
            Msg::CreateChannel(dc, config) => self.create_channel(dc, config),
            Msg::ChannelSend(dc, m) => {
                let (binary, data) = match m {
                    DataChannelMessage::Text(t) => (false, t.into_bytes()),
                    DataChannelMessage::Binary(b) => (true, b),
                };
                if let Some(c) = self.chans.iter_mut().find(|c| c.dc == dc) {
                    // Counted even when not open (dropped): the DOM counted it in bufferedAmount.
                    c.accepted += data.len() as u64;
                    if c.open {
                        c.queued.push_back((binary, data));
                    }
                }
                self.flush_channels();
            },
            Msg::ChannelClose(dc) => {
                let Some(i) = self.chans.iter().position(|c| c.dc == dc) else {
                    return;
                };
                match self.chans[i].cid {
                    Some(cid) if self.chans[i].open => {
                        // str0m sends the stream reset; ChannelClose finishes it.
                        self.dc_event(dc, DataChannelEvent::StateChange(DataChannelState::Closing));
                        self.rtc.direct_api().close_data_channel(cid);
                    },
                    _ => {
                        self.chans.remove(i);
                        self.dc_event(dc, DataChannelEvent::StateChange(DataChannelState::Closed));
                        self.dc_event(dc, DataChannelEvent::Close);
                    },
                }
            },
            Msg::Quit => self.closed = true,
        }
        self.drain();
    }

    /// What script (and through it the signalling) may see of a local description or candidate:
    /// each host candidate's address replaced by its mDNS name, or the line dropped when it has
    /// none (fail closed); a reflexive or relayed candidate's related address as 0.0.0.0 0. Any
    /// other candidate line that names one of our host addresses is dropped too.
    fn scrub_sdp(&self, sdp: &str) -> String {
        scrub_sdp_with(sdp, &self.host_names.iter().map(|(ip, n)| (*ip, n.as_ref().map(|n| n.as_str()))).collect::<Vec<_>>())
    }

    /// A remote candidate, trickled or from a description: a `.local` name is resolved over
    /// mDNS off this thread (it comes back as an address); an address goes to ICE.
    fn add_remote_candidate(&mut self, line: &str) {
        let line = line.trim();
        let body = line.strip_prefix("a=").unwrap_or(line);
        if body.is_empty() || !body.starts_with("candidate:") && body.split_ascii_whitespace().count() < 8 {
            // An end-of-candidates marker (empty) or not a candidate.
            return;
        }
        let toks: Vec<&str> = body.split_ascii_whitespace().collect();
        if let Some(host) = toks.get(4) &&
            crate::mdns::is_mdns_name(host)
        {
            let (host, body, tx) = ((*host).to_owned(), body.to_owned(), self.tx.clone());
            let _ = thread::Builder::new()
                .name("PartiiMdnsQuery".to_owned())
                .spawn(move || match crate::mdns::resolve(&host, Duration::from_secs(5)) {
                    Some(ip) => {
                        let mut t: Vec<String> = body.split_ascii_whitespace().map(str::to_owned).collect();
                        t[4] = ip.to_string();
                        let _ = tx.send(Msg::AddCandidate(t.join(" ")));
                    },
                    None => debug!("webrtc: remote candidate name {host} not resolved"),
                });
            return;
        }
        let Some(n) = crate::sdp_norm::normalize_candidate_line(body) else {
            debug!("webrtc: remote candidate not understood: {body}");
            return;
        };
        match Candidate::from_sdp_string(&n) {
            Ok(c) => {
                rtc_dbg!("remote candidate {}", c.addr());
                self.note_remote_type(c.addr(), &n);
                self.rtc.add_remote_candidate(c);
            },
            Err(e) => debug!("webrtc: remote candidate {n}: {e:?}"),
        }
    }

    /// The first ICE server's host and port (`stun:`, `turn:`; UDP), resolved off this thread.
    fn start_stun(&mut self, url: &str) {
        let u = url.trim();
        let Some(rest) = u
            .strip_prefix("stun:")
            .or_else(|| u.strip_prefix("turn:"))
            .map(|r| r.trim_start_matches("//"))
        else {
            debug!("webrtc: ICE server {u} not used for STUN");
            return;
        };
        let rest = rest.split('?').next().unwrap_or(rest);
        let hostport = if rest.starts_with('[') || rest.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
            rest.to_owned()
        } else {
            format!("{rest}:3478")
        };
        if !self.sockets.iter().any(|(a, _)| a.is_ipv4()) {
            return;
        }
        self.stun.active = true;
        self.stun.sent_at = Some(Instant::now());
        let tx = self.tx.clone();
        let _ = thread::Builder::new()
            .name("PartiiStunDns".to_owned())
            .spawn(move || {
                use std::net::ToSocketAddrs;
                match hostport.to_socket_addrs() {
                    Ok(mut it) => {
                        if let Some(a) = it.find(|a| a.is_ipv4()) {
                            let _ = tx.send(Msg::StunServer(a));
                        }
                    },
                    Err(e) => debug!("webrtc: STUN server {hostport}: {e}"),
                }
            });
    }

    /// A binding request to the STUN server from each IPv4 host socket (not loopback).
    fn send_stun(&mut self) {
        let Some(server) = self.stun.server else {
            return;
        };
        self.stun.txs.clear();
        self.stun.sent_at = Some(Instant::now());
        for (addr, sock) in &self.sockets {
            if !addr.is_ipv4() || addr.ip().is_loopback() {
                continue;
            }
            let id: [u8; 12] = uuid::Uuid::new_v4().as_bytes()[..12].try_into().unwrap();
            let mut m = Vec::with_capacity(20);
            m.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
            m.extend_from_slice(&STUN_MAGIC.to_be_bytes());
            m.extend_from_slice(&id);
            if sock.send_to(&m, server).is_ok() {
                self.stun.txs.push((id, *addr));
            }
        }
    }

    /// A STUN binding response to one of our requests: a server-reflexive candidate (never a
    /// private or host address). True when the packet was ours (str0m doesn't see it).
    fn stun_response(&mut self, data: &[u8], _source: SocketAddr, destination: SocketAddr) -> bool {
        if self.stun.txs.is_empty() || data.len() < 20 || data[0..2] != [0x01, 0x01] {
            return false;
        }
        let Some(i) = self.stun.txs.iter().position(|(id, base)| data[8..20] == id[..] && *base == destination) else {
            return false;
        };
        let (_, base) = self.stun.txs.remove(i);
        if let Some(mapped) = stun_mapped_address(data) {
            let private = match mapped.ip() {
                IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified() || v.octets()[0] == 100 && (v.octets()[1] & 0xC0) == 64,
                IpAddr::V6(_) => true,
            };
            let is_host = self.host_names.iter().any(|(ip, _)| *ip == mapped.ip());
            if private || is_host {
                rtc_dbg!("srflx {mapped} not published (private or a host address)");
            } else if let Ok(c) = Candidate::server_reflexive(mapped, base, "udp") {
                let line = c.to_sdp_string();
                if self.rtc.add_local_candidate(c).is_some() {
                    self.local_types.push((mapped, "srflx"));
                    rtc_dbg!("srflx candidate {mapped} (base {base})");
                    // A description already went out: trickle it.
                    if self.last_local.is_some() {
                        let scrubbed = self.scrub_sdp(&format!("a={line}\r\n"));
                        if let Some(l) = scrubbed.lines().next().and_then(|l| l.strip_prefix("a=")) {
                            self.signaller.on_ice_candidate(
                                &self.controller,
                                IceCandidate {
                                    sdp_mline_index: 0,
                                    candidate: l.to_owned(),
                                },
                            );
                        }
                    }
                }
            }
        }
        if self.stun.txs.is_empty() {
            self.stun_done();
        }
        true
    }

    fn stun_tick(&mut self, now: Instant) {
        if !self.stun.active {
            return;
        }
        let Some(t) = self.stun.sent_at else {
            return;
        };
        if now - t >= STUN_WAIT {
            self.stun.txs.clear();
            self.stun_done();
        } else if !self.stun.retried && self.stun.server.is_some() && now - t >= Duration::from_millis(500) {
            // One retransmission (UDP), with the same deadline.
            self.stun.retried = true;
            let ids = std::mem::take(&mut self.stun.txs);
            let server = self.stun.server.unwrap();
            for (id, base) in ids {
                if let Some((_, sock)) = self.sockets.iter().find(|(a, _)| *a == base) {
                    let mut m = Vec::with_capacity(20);
                    m.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
                    m.extend_from_slice(&STUN_MAGIC.to_be_bytes());
                    m.extend_from_slice(&id);
                    let _ = sock.send_to(&m, server);
                }
                self.stun.txs.push((id, base));
            }
            self.stun.sent_at = Some(t);
        }
    }

    fn stun_done(&mut self) {
        if !self.stun.active {
            return;
        }
        self.stun.active = false;
        if std::mem::take(&mut self.stun.complete_pending) && !self.closed {
            self.signaller
                .update_gathering_state(GatheringState::Complete);
        }
    }

    /// Gathering is over at setLocalDescription, unless a STUN request is still out.
    fn gathering_complete(&mut self) {
        if self.stun.active {
            self.stun.complete_pending = true;
            self.signaller
                .update_gathering_state(GatheringState::Gathering);
        } else {
            self.signaller
                .update_gathering_state(GatheringState::Complete);
        }
    }

    fn create_offer(&mut self) -> Result<SessionDescription, String> {
        // A new offer replaces an unanswered one: its new m-lines are made again.
        if let Some((_, added)) = self.pending.take() {
            for t in &mut self.trs {
                if !t.negotiated && added.iter().any(|(id, _)| *id == t.id) {
                    t.mid = None;
                }
            }
            self.undo_pending_chans();
        }
        let mut api = self.rtc.sdp_api();
        // Channels made before the session had an m=application: this offer adds it (str0m adds the
        // m-line with the first one).
        if !self.has_app {
            for c in &mut self.chans {
                if c.cid.is_none() {
                    c.cid = Some(api.add_channel_with_config(c.config.clone()));
                    self.pending_chans.push(c.dc);
                }
            }
        }
        let mut added = vec![];
        for t in &mut self.trs {
            if t.stopped || t.kind != MediaStreamType::Audio {
                continue;
            }
            if !t.negotiated {
                if t.stop_requested {
                    t.stopped = true;
                    continue;
                }
                let mid = api.add_media(
                    MediaKind::Audio,
                    to_str0m(t.direction),
                    None,
                    t.send.as_ref().map(|s| s.track.id().to_string()),
                    None,
                );
                t.mid = Some(mid);
                added.push((t.id, mid));
            } else if let Some(mid) = t.mid {
                if t.stop_requested {
                    api.stop_media(mid);
                } else {
                    api.set_direction(mid, to_str0m(t.direction));
                }
            }
        }
        let applied = api.apply();
        self.drain();
        match applied {
            Some((offer, pending)) => {
                self.pending = Some((pending, added));
                Ok(SessionDescription {
                    type_: SdpType::Offer,
                    sdp: self.scrub_sdp(&offer.to_sdp_string()),
                })
            },
            None => self
                .last_local
                .clone()
                .map(|d| SessionDescription {
                    type_: SdpType::Offer,
                    sdp: d.sdp,
                })
                .ok_or_else(|| "nothing to offer: add a transceiver first".to_owned()),
        }
    }

    fn set_description(
        &mut self,
        which: DescriptionType,
        desc: SessionDescription,
    ) -> Result<(), String> {
        if self.closed {
            return Err("InvalidStateError: closed".into());
        }
        match (which, desc.type_) {
            (DescriptionType::Local, SdpType::Offer) => {
                rtc_dbg!("local offer: {}", sdp_ice_lines(&desc.sdp));
                // Our own offer (from createOffer): its mids are now the transceivers'.
                if self.pending.is_none() {
                    return Err("InvalidModificationError: no offer was created".into());
                }
                self.last_local = Some(desc);
                self.set_signaling(SignalingState::HaveLocalOffer);
                self.gathering_complete();
                self.report(&[]);
                Ok(())
            },
            (DescriptionType::Local, SdpType::Answer) => {
                if self.make_answer().is_none() {
                    return Err("InvalidStateError: no remote offer".into());
                }
                self.last_local = Some(desc);
                self.offered.clear();
                self.answer = None;
                let fire = self.refresh_directions();
                self.set_signaling(SignalingState::Stable);
                self.gathering_complete();
                self.report(&fire);
                Ok(())
            },
            (DescriptionType::Remote, SdpType::Answer) => {
                rtc_dbg!("remote answer: {}", sdp_ice_lines(&desc.sdp));
                let Some((pending, added)) = self.pending.take() else {
                    return Err("InvalidStateError: no local offer".into());
                };
                // Candidate lines in the shape str0m parses (sdp_norm.rs: Calls' were dropped silently).
                let (sdp, named) = split_mdns_candidates(&desc.sdp);
                self.note_sdp_types(&sdp);
                let sdp = crate::sdp_norm::normalize_sdp(&sdp);
                let answer = SdpAnswer::from_sdp_string(&sdp)
                    .map_err(|e| format!("OperationError: {e:?}"))?;
                self.warn_no_remote_candidates(&sdp, crate::sdp_parsed_candidates!(answer) + named.len(), "answer");
                let r = self.rtc.sdp_api().accept_answer(pending, answer);
                if let Err(e) = r {
                    rtc_dbg!("accept_answer: {e:?}");
                    self.drain();
                    return Err(format!("OperationError: {e:?}"));
                }
                for line in named {
                    self.add_remote_candidate(&line);
                }
                if !self.pending_chans.is_empty() || sdp.contains("m=application") {
                    self.pending_chans.clear();
                    self.app_ready();
                }
                for t in &mut self.trs {
                    if added.iter().any(|(id, _)| *id == t.id) {
                        t.negotiated = true;
                    }
                    if t.stop_requested {
                        t.stopped = true;
                    }
                }
                self.drain();
                let fire = self.refresh_directions();
                self.set_signaling(SignalingState::Stable);
                self.report(&fire);
                Ok(())
            },
            (DescriptionType::Remote, SdpType::Offer) => {
                rtc_dbg!("remote offer: {}", sdp_ice_lines(&desc.sdp));
                let (sdp, named) = split_mdns_candidates(&desc.sdp);
                self.note_sdp_types(&sdp);
                let sdp = crate::sdp_norm::normalize_sdp(&sdp);
                let offer = SdpOffer::from_sdp_string(&sdp)
                    .map_err(|e| format!("OperationError: {e:?}"))?;
                self.warn_no_remote_candidates(&sdp, crate::sdp_parsed_candidates!(offer) + named.len(), "offer");
                // A remote offer rolls back an unanswered local one.
                if let Some((_, added)) = self.pending.take() {
                    for t in &mut self.trs {
                        if !t.negotiated && added.iter().any(|(id, _)| *id == t.id) {
                            t.mid = None;
                        }
                    }
                    self.undo_pending_chans();
                }
                let answer = self.rtc.sdp_api().accept_offer(offer);
                self.drain();
                let answer = answer.map_err(|e| format!("OperationError: {e:?}"))?;
                for line in named {
                    self.add_remote_candidate(&line);
                }
                if sdp.contains("m=application") {
                    self.app_ready();
                }
                self.offered.clear();
                for mid in offer_mids(&sdp) {
                    let Some((d, kind)) = self.rtc.media(mid).map(|m| (m.direction(), m.kind())) else {
                        continue;
                    };
                    self.associate_remote_media(mid, kind);
                    self.offered.push((mid, d));
                }
                self.answer = Some(answer.to_sdp_string());
                self.make_answer();
                self.set_signaling(SignalingState::HaveRemoteOffer);
                // New m-lines are known now (MediaAdded): ontrack fires for them before the
                // promise resolves, as in browsers.
                let fire = self.refresh_directions();
                self.report(&fire);
                Ok(())
            },
            (_, SdpType::Rollback) => {
                if self.pending.take().is_some() {
                    self.undo_pending_chans();
                }
                self.answer = None;
                self.set_signaling(SignalingState::Stable);
                Ok(())
            },
            (_, SdpType::Pranswer) => Err("pranswer is not supported".into()),
        }
    }

    /// The answer to the current remote offer as script sees it: each m-line's direction is what
    /// the offer allows intersected with its transceiver's direction (a remote-made transceiver is
    /// recvonly until script sets it or addTrack takes it), applied to the session too, so we
    /// never claim to send on a line we have nothing for. None: no remote offer.
    fn make_answer(&mut self) -> Option<String> {
        let raw = self.answer.clone()?;
        let mut dirs = vec![];
        for &(mid, offered) in &self.offered {
            let want = self
                .trs
                .iter()
                .find(|t| t.mid == Some(mid) && !t.stopped)
                .map(|t| to_str0m(t.direction))
                .unwrap_or(offered);
            let d = intersect(offered, want);
            rtc_dbg!("answer m-line {mid}: offer allows {offered:?}, transceiver {want:?} -> {d:?}");
            if self.rtc.media(mid).is_some_and(|m| m.direction() != d) {
                // Session state only: the change belongs to this answer, no new offer.
                self.rtc.sdp_api().set_direction(mid, d);
            }
            dirs.push((mid.to_string(), d));
        }
        Some(self.scrub_sdp(&set_sdp_directions(&raw, &dirs)))
    }

    /// A remote candidate's type, from its line ("... typ srflx ..."), by its address.
    fn note_remote_type(&mut self, addr: SocketAddr, line: &str) {
        let mut toks = line.split_ascii_whitespace();
        let typ = toks.by_ref().find(|t| *t == "typ").and_then(|_| toks.next());
        let typ = match typ {
            Some("host") => "host",
            Some("srflx") => "srflx",
            Some("prflx") => "prflx",
            Some("relay") => "relay",
            _ => return,
        };
        self.remote_types.retain(|(a, _)| *a != addr);
        self.remote_types.push((addr, typ));
    }

    /// The IP candidates in a remote description (str0m takes those itself).
    fn note_sdp_types(&mut self, sdp: &str) {
        for l in sdp.lines() {
            let Some(body) = l.trim().strip_prefix("a=") else { continue };
            if !body.starts_with("candidate:") {
                continue;
            }
            let t: Vec<&str> = body.split_ascii_whitespace().collect();
            let (Some(ip), Some(port)) = (t.get(4), t.get(5)) else { continue };
            let (Ok(ip), Ok(port)) = (ip.parse::<std::net::IpAddr>(), port.parse::<u16>()) else {
                continue;
            };
            self.note_remote_type(SocketAddr::new(ip, port), body);
        }
    }

    /// transport, candidate-pair and the two candidates of the selected pair: ids, states and types
    /// only. Addresses stay out (the page has the mDNS names it was given, nothing more).
    fn transport_stats(&self, now: f64) -> Vec<RtpStats> {
        let pair = self
            .selected
            .or_else(|| self.last_pair.map(|(l, r)| (l, r, None)))
            .filter(|_| self.ice_connected);
        let Some((local, remote, rtt)) = pair else {
            return vec![];
        };
        let ty = |list: &[(SocketAddr, &'static str)], a: SocketAddr, d: &'static str| {
            list.iter().find(|(x, _)| *x == a).map_or(d, |(_, t)| *t)
        };
        let lt = ty(&self.local_types, local, "host");
        let rt = ty(&self.remote_types, remote, "prflx");
        let entry = |id: &str, type_: &'static str, extra: String| RtpStats {
            id: id.into(),
            type_,
            kind: "",
            ssrc: 0,
            mid: None,
            bytes: 0,
            packets: 0,
            packets_lost: 0,
            jitter: 0.,
            audio_level: 0.,
            round_trip_time: None,
            timestamp: now,
            extra,
        };
        let rtt = rtt.map_or(String::new(), |d| format!(",\"currentRoundTripTime\":{}", d.as_secs_f64()));
        let dtls = if self.dtls_connected { "connected" } else { "connecting" };
        vec![
            entry(
                "T01",
                "transport",
                format!(",\"selectedCandidatePairId\":\"CP01\",\"dtlsState\":\"{dtls}\",\"iceState\":\"connected\""),
            ),
            entry(
                "CP01",
                "candidate-pair",
                format!(
                    ",\"transportId\":\"T01\",\"localCandidateId\":\"CL01\",\"remoteCandidateId\":\"CR01\",\"state\":\"succeeded\",\"nominated\":true,\"selected\":true{rtt}"
                ),
            ),
            entry(
                "CL01",
                "local-candidate",
                format!(",\"transportId\":\"T01\",\"candidateType\":\"{lt}\",\"protocol\":\"udp\""),
            ),
            entry(
                "CR01",
                "remote-candidate",
                format!(",\"transportId\":\"T01\",\"candidateType\":\"{rt}\",\"protocol\":\"udp\""),
            ),
        ]
    }

    fn stats(&self) -> Vec<RtpStats> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.)
            .unwrap_or(0.);
        let mut v = vec![];
        for t in &self.trs {
            let kind = if t.kind == MediaStreamType::Audio {
                "audio"
            } else {
                "video"
            };
            let mid = t.mid.map(|m| m.to_string());
            if receives(t.current) || t.packets_in > 0 {
                v.push(RtpStats {
                    id: format!("IT{}", t.id.0),
                    type_: "inbound-rtp",
                    kind,
                    ssrc: 0,
                    mid: mid.clone(),
                    bytes: t.bytes_in,
                    packets: t.packets_in,
                    packets_lost: t.lost_in,
                    jitter: 0.,
                    audio_level: t.level_in,
                    round_trip_time: None,
                    timestamp: now,
                    extra: String::new(),
                });
            }
            if sends(t.current) || t.packets_out > 0 {
                v.push(RtpStats {
                    id: format!("OT{}", t.id.0),
                    type_: "outbound-rtp",
                    kind,
                    ssrc: 0,
                    mid,
                    bytes: t.bytes_out,
                    packets: t.packets_out,
                    packets_lost: 0,
                    jitter: 0.,
                    audio_level: 0.,
                    round_trip_time: None,
                    timestamp: now,
                    extra: String::new(),
                });
            }
        }
        v.extend(self.transport_stats(now));
        v
    }

    fn close(&mut self) {
        self.closed = true;
        // Tell the peer (SCTP shutdown, RTCP BYE, DTLS close_notify) before the sockets go: its
        // channels then fail and close at once instead of on the consent timeout.
        if self.rtc.is_alive() && self.rtc.close().is_ok() {
            let _ = self.drain();
        }
        self.stop_sockets.store(true, Ordering::Relaxed);
        self.rtc.disconnect();
        for t in &mut self.trs {
            t.send = None;
            t.recv.end();
        }
        for c in std::mem::take(&mut self.chans) {
            self.dc_event(c.dc, DataChannelEvent::StateChange(DataChannelState::Closed));
        }
        self.set_signaling(SignalingState::Closed);
        if self.pc_state != PeerConnectionState::Closed {
            self.pc_state = PeerConnectionState::Closed;
            self.signaller
                .update_connection_state(PeerConnectionState::Closed);
        }
        self.signaller.close();
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::*;

    #[test]
    fn data_channel_options_round_trip() {
        // partii-net's channel: unordered, maxRetransmits 0, in-band (DCEP).
        let init = DataChannelInit {
            label: "d".into(),
            ordered: false,
            max_retransmits: Some(0),
            ..Default::default()
        };
        let c = channel_config(&init);
        assert_eq!(c.label, "d");
        assert!(!c.ordered);
        assert_eq!(c.reliability, Reliability::MaxRetransmits { retransmits: 0 });
        assert_eq!(c.negotiated, None);
        let back = init_from_config(&c, Some(1));
        assert_eq!((back.label.as_str(), back.ordered, back.max_retransmits, back.max_packet_life_time, back.negotiated, back.id),
                   ("d", false, Some(0), None, false, Some(1)));
        // Out-of-band (negotiated: true, id 7), max packet lifetime.
        let init = DataChannelInit {
            label: "n".into(),
            negotiated: true,
            id: Some(7),
            max_packet_life_time: Some(250),
            ..Default::default()
        };
        let c = channel_config(&init);
        assert_eq!(c.negotiated, Some(7));
        assert_eq!(c.reliability, Reliability::MaxPacketLifetime { lifetime: 250 });
        let back = init_from_config(&c, None);
        assert_eq!((back.negotiated, back.id, back.max_packet_life_time), (true, Some(7), Some(250)));
        // negotiated: false ignores an id (the DOM would have refused it anyway).
        let c = channel_config(&DataChannelInit { id: Some(3), ..Default::default() });
        assert_eq!((c.negotiated, c.reliability.clone(), c.ordered), (None, Reliability::Reliable, true));
    }

    #[test]
    fn answer_directions_follow_the_transceiver() {
        assert_eq!(intersect(Direction::SendRecv, Direction::RecvOnly), Direction::RecvOnly);
        assert_eq!(intersect(Direction::SendRecv, Direction::SendRecv), Direction::SendRecv);
        assert_eq!(intersect(Direction::RecvOnly, Direction::SendRecv), Direction::RecvOnly);
        assert_eq!(intersect(Direction::SendOnly, Direction::RecvOnly), Direction::Inactive);
        let s = "v=0\r\nm=audio 9 X 111\r\na=mid:0\r\na=sendrecv\r\nm=audio 9 X 111\r\na=mid:1\r\na=sendrecv\r\nm=audio 9 X 111\r\na=mid:2\r\n";
        let out = set_sdp_directions(s, &[("0".into(), Direction::RecvOnly), ("2".into(), Direction::SendOnly)]);
        assert_eq!(out, "v=0\r\nm=audio 9 X 111\r\na=mid:0\r\na=recvonly\r\nm=audio 9 X 111\r\na=mid:1\r\na=sendrecv\r\nm=audio 9 X 111\r\na=sendonly\r\na=mid:2\r\n");
        assert_eq!(offer_mids(s).iter().map(|m| m.to_string()).collect::<Vec<_>>(), ["0", "1", "2"]);
    }

    const NAME: &str = "0a1b2c3d-1111-4222-8333-444455556666.local";

    fn sdp(lines: &[&str]) -> String {
        let mut s = "v=0\r\no=str0m-0.25 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\n".to_owned();
        for l in lines {
            s.push_str(l);
            s.push_str("\r\n");
        }
        s
    }

    #[test]
    fn host_candidates_become_names_or_go() {
        let ip: IpAddr = "192.168.122.40".parse().unwrap();
        let host = "a=candidate:1 1 udp 2130706175 192.168.122.40 50000 typ host";
        let srflx = "a=candidate:2 1 udp 1694498815 203.0.113.9 61000 typ srflx raddr 192.168.122.40 rport 50000";
        let other = "a=candidate:3 1 udp 2130706175 10.9.9.9 50001 typ host";
        let input = sdp(&[host, srflx, other]);
        // With a name: the host line names it, the srflx line hides its base, the unknown host goes.
        let out = scrub_sdp_with(&input, &[(ip, Some(NAME))]);
        assert!(out.contains(&format!("a=candidate:1 1 udp 2130706175 {NAME} 50000 typ host\r\n")), "{out}");
        assert!(out.contains("typ srflx raddr 0.0.0.0 rport 0\r\n"), "{out}");
        assert!(!out.contains("192.168.") && !out.contains("10.9.9.9"), "{out}");
        assert!(out.starts_with("v=0\r\n") && out.contains("c=IN IP4 0.0.0.0\r\n"));
        // Without mDNS (fail closed): no host line at all, the srflx stays.
        let out = scrub_sdp_with(&input, &[(ip, None)]);
        assert!(!out.contains("typ host"), "{out}");
        assert!(out.contains("203.0.113.9 61000 typ srflx raddr 0.0.0.0 rport 0"), "{out}");
        assert!(!out.contains("192.168."), "{out}");
    }

    #[test]
    fn remote_names_are_split_out() {
        let named = format!("a=candidate:1 1 udp 2122260223 {NAME} 54321 typ host generation 0");
        let input = sdp(&[&named, "a=candidate:2 1 udp 1 203.0.113.9 3478 typ relay raddr 0.0.0.0 rport 0"]);
        let (rest, lines) = split_mdns_candidates(&input);
        assert_eq!(lines, vec![named.trim_start_matches("a=").to_owned()]);
        assert!(!rest.contains(".local") && rest.contains("typ relay"));
    }

    #[test]
    fn stun_xor_mapped_address() {
        // A binding success with XOR-MAPPED-ADDRESS 203.0.113.9:61000.
        let port = 61000u16 ^ (STUN_MAGIC >> 16) as u16;
        let ip: Vec<u8> = [203u8, 0, 113, 9].iter().zip(STUN_MAGIC.to_be_bytes()).map(|(a, b)| a ^ b).collect();
        let mut m = vec![0x01, 0x01, 0x00, 12];
        m.extend_from_slice(&STUN_MAGIC.to_be_bytes());
        m.extend_from_slice(&[7; 12]);
        m.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        m.extend_from_slice(&port.to_be_bytes());
        m.extend_from_slice(&ip);
        assert_eq!(stun_mapped_address(&m), Some("203.0.113.9:61000".parse().unwrap()));
    }

    /// A registered name resolves in process, each registration is a fresh name, and a dropped
    /// name is no longer answered.
    #[test]
    fn names_resolve_in_process() {
        let n = crate::mdns::register("127.0.0.1".parse().unwrap());
        let Some(n) = n else {
            eprintln!("no mDNS responder here (5353 not bindable): skipped");
            return;
        };
        assert!(crate::mdns::is_mdns_name(n.as_str()));
        assert_eq!(
            crate::mdns::resolve(n.as_str(), Duration::from_millis(100)),
            Some("127.0.0.1".parse().unwrap())
        );
        let other = crate::mdns::register("127.0.0.1".parse().unwrap()).unwrap();
        assert_ne!(n.as_str(), other.as_str(), "a fresh name each time");
        let s = n.as_str().to_owned();
        drop(n);
        // Gone once dropped (nothing else answers a random name).
        assert_eq!(crate::mdns::resolve(&s, Duration::from_millis(300)), None);
    }
}

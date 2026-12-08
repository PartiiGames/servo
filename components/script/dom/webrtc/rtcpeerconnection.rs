/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsval::{ObjectValue, UndefinedValue};
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use js::rust::wrappers2::{JS_ParseJSON, MapSet, NewMapObject};
use rustc_hash::FxHashMap;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object_with_proto;
use servo_media::ServoMedia;
use servo_media::streams::MediaStreamType;
use servo_media::streams::live::{self, AudioFormat};
use servo_media::streams::registry::MediaStreamId;
use stylo_atoms::Atom;
use servo_media::webrtc::{
    BundlePolicy, DataChannelEvent, DataChannelId, DataChannelState, DescriptionType,
    GatheringState, IceCandidate, IceConnectionState, PeerConnectionState, RtpStats, SdpType,
    SessionDescription, SignalingState, TransceiverId, TransceiverState, WebRtcController,
    WebRtcSignaller,
};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::RTCDataChannelBinding::RTCDataChannelInit;
use crate::dom::bindings::codegen::Bindings::RTCIceCandidateBinding::RTCIceCandidateInit;
use crate::dom::bindings::codegen::Bindings::RTCPeerConnectionBinding::{
    RTCAnswerOptions, RTCBundlePolicy, RTCConfiguration, RTCIceConnectionState,
    RTCIceGatheringState, RTCOfferOptions, RTCPeerConnectionMethods, RTCPeerConnectionState,
    RTCRtpTransceiverInit, RTCSignalingState,
};
use crate::dom::bindings::codegen::Bindings::RTCRtpReceiverBinding::RTCRtpReceiverMethods;
use crate::dom::bindings::codegen::Bindings::RTCRtpSenderBinding::RTCRtpSenderMethods;
use crate::dom::bindings::codegen::Bindings::RTCRtpTransceiverBinding::RTCRtpTransceiverDirection;
use crate::dom::bindings::codegen::Bindings::RTCRtpTransceiverBinding::RTCRtpTransceiverMethods;
use crate::dom::bindings::codegen::Bindings::RTCSessionDescriptionBinding::{
    RTCSdpType, RTCSessionDescriptionInit,
};
use crate::dom::bindings::codegen::UnionTypes::{MediaStreamTrackOrString, StringOrStringSequence};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::USVString;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::rtcdatachannel::RTCDataChannel;
use crate::dom::rtcdatachannelevent::RTCDataChannelEvent;
use crate::dom::rtcicecandidate::RTCIceCandidate;
use crate::dom::rtcpeerconnectioniceevent::RTCPeerConnectionIceEvent;
use crate::dom::rtcrtpreceiver::RTCRtpReceiver;
use crate::dom::rtcrtpsender::RTCRtpSender;
use crate::dom::rtcrtptransceiver::{self, RTCRtpTransceiver};
use crate::dom::rtcsessiondescription::RTCSessionDescription;
use crate::dom::rtctrackevent::RTCTrackEvent;
use crate::dom::window::Window;
use crate::dom::{Promise, RootedPromise};
use crate::realms::enter_auto_realm;
use crate::tasks::task_source::SendableTaskSource;

#[dom_struct]
pub(crate) struct RTCPeerConnection {
    eventtarget: EventTarget,
    #[ignore_malloc_size_of = "defined in servo-media"]
    #[no_trace]
    controller: DomRefCell<Option<WebRtcController>>,
    closed: Cell<bool>,
    local_description: MutNullableDom<RTCSessionDescription>,
    remote_description: MutNullableDom<RTCSessionDescription>,
    gathering_state: Cell<RTCIceGatheringState>,
    ice_connection_state: Cell<RTCIceConnectionState>,
    signaling_state: Cell<RTCSignalingState>,
    connection_state: Cell<RTCPeerConnectionState>,
    transceivers: DomRefCell<Vec<Dom<RTCRtpTransceiver>>>,
    #[ignore_malloc_size_of = "defined in servo-media"]
    data_channels: DomRefCell<FxHashMap<DataChannelId, Dom<RTCDataChannel>>>,
}

struct RTCSignaller {
    trusted: Trusted<RTCPeerConnection>,
    task_source: SendableTaskSource,
}

impl WebRtcSignaller for RTCSignaller {
    fn on_ice_candidate(&self, _: &WebRtcController, candidate: IceCandidate) {
        let this = self.trusted.clone();
        self.task_source.queue(task!(on_ice_candidate: move |cx| {
            let this = this.root();
            this.on_ice_candidate(cx, candidate);
        }));
    }

    fn on_negotiation_needed(&self, _: &WebRtcController) {
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(on_negotiation_needed: move |cx| {
                let this = this.root();
                this.on_negotiation_needed(cx);
            }));
    }

    fn update_gathering_state(&self, state: GatheringState) {
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(update_gathering_state: move |cx| {
                let this = this.root();
                this.update_gathering_state(cx, state);
            }));
    }

    fn update_ice_connection_state(&self, state: IceConnectionState) {
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(update_ice_connection_state: move |cx| {
                let this = this.root();
                this.update_ice_connection_state(cx, state);
            }));
    }

    fn update_signaling_state(&self, state: SignalingState) {
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(update_signaling_state: move |cx| {
                let this = this.root();
                this.update_signaling_state(cx, state);
            }));
    }

    fn on_add_stream(&self, id: &MediaStreamId, ty: MediaStreamType) {
        let this = self.trusted.clone();
        let id = *id;
        self.task_source.queue(task!(on_add_stream: move |cx| {
            let this = this.root();
            this.on_add_stream(cx, id, ty, );
        }));
    }

    fn on_data_channel_event(
        &self,
        channel: DataChannelId,
        event: DataChannelEvent,
        _: &WebRtcController,
    ) {
        // XXX(ferjm) get label and options from channel properties.
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(on_data_channel_event: move |cx| {
                let this = this.root();
                let global = this.global();
                let mut realm = enter_auto_realm(cx, &*global);
                this.on_data_channel_event(&mut realm.current_realm(), channel, event);
            }));
    }

    fn close(&self) {
        // do nothing
    }

    fn on_transceivers(&self, states: Vec<TransceiverState>) {
        let this = self.trusted.clone();
        self.task_source.queue(task!(on_transceivers: move |cx| {
            let this = this.root();
            this.on_transceivers(cx, states);
        }));
    }

    fn update_connection_state(&self, state: PeerConnectionState) {
        let this = self.trusted.clone();
        self.task_source
            .queue(task!(update_connection_state: move |cx| {
                let this = this.root();
                this.update_connection_state(cx, state);
            }));
    }
}

impl RTCPeerConnection {
    pub(crate) fn new_inherited() -> RTCPeerConnection {
        RTCPeerConnection {
            eventtarget: EventTarget::new_inherited(),
            controller: DomRefCell::new(None),
            closed: Cell::new(false),
            local_description: Default::default(),
            remote_description: Default::default(),
            gathering_state: Cell::new(RTCIceGatheringState::New),
            ice_connection_state: Cell::new(RTCIceConnectionState::New),
            signaling_state: Cell::new(RTCSignalingState::Stable),
            connection_state: Cell::new(RTCPeerConnectionState::New),
            transceivers: DomRefCell::new(vec![]),
            data_channels: DomRefCell::new(FxHashMap::default()),
        }
    }

    fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        config: &RTCConfiguration,
    ) -> DomRoot<RTCPeerConnection> {
        let this = reflect_weak_referenceable_dom_object_with_proto(
            cx,
            Rc::new(RTCPeerConnection::new_inherited()),
            window,
            proto,
        );
        let signaller = this.make_signaller();
        *this.controller.borrow_mut() = Some(ServoMedia::get().create_webrtc(signaller));
        if let Some(ref servers) = config.iceServers
            && let Some(server) = servers.first()
        {
            let server = match server.urls {
                StringOrStringSequence::String(ref s) => Some(s.clone()),
                StringOrStringSequence::StringSequence(ref s) => s.first().cloned(),
            };
            if let Some(server) = server {
                let policy = match config.bundlePolicy {
                    RTCBundlePolicy::Balanced => BundlePolicy::Balanced,
                    RTCBundlePolicy::Max_compat => BundlePolicy::MaxCompat,
                    RTCBundlePolicy::Max_bundle => BundlePolicy::MaxBundle,
                };
                this.controller
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .configure(String::from(server), policy);
            }
        }
        this
    }

    pub(crate) fn get_webrtc_controller(&self) -> &DomRefCell<Option<WebRtcController>> {
        &self.controller
    }

    fn make_signaller(&self) -> Box<dyn WebRtcSignaller> {
        let trusted = Trusted::new(self);
        Box::new(RTCSignaller {
            trusted,
            task_source: self.global().task_manager().networking_task_source().into(),
        })
    }

    fn on_ice_candidate(&self, cx: &mut JSContext, candidate: IceCandidate) {
        if self.closed.get() {
            return;
        }
        let candidate = RTCIceCandidate::new(
            cx,
            self.global().as_window(),
            candidate.candidate.into(),
            None,
            Some(candidate.sdp_mline_index as u16),
            None,
        );
        let event = RTCPeerConnectionIceEvent::new(
            cx,
            self.global().as_window(),
            atom!("icecandidate"),
            Some(&candidate),
            None,
            true,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    fn on_negotiation_needed(&self, cx: &mut JSContext) {
        if self.closed.get() {
            return;
        }
        let event = Event::new(
            cx,
            &self.global(),
            atom!("negotiationneeded"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    fn on_add_stream(&self, cx: &mut JSContext, id: MediaStreamId, ty: MediaStreamType) {
        if self.closed.get() {
            return;
        }
        // Legacy backends (stream based): a receiver and transceiver just for the event.
        let global = self.global();
        let track = MediaStreamTrack::new(cx, &global, id, ty);
        let receiver = RTCRtpReceiver::new(cx, &global, &track);
        let sender = RTCRtpSender::new(cx, &global, None);
        let transceiver = RTCRtpTransceiver::new(
            cx,
            &global,
            self,
            TransceiverId::new(),
            RTCRtpTransceiverDirection::Recvonly,
            &sender,
            &receiver,
        );
        let event = RTCTrackEvent::new(
            cx,
            global.as_window(),
            atom!("track"),
            false,
            false,
            &track,
            &receiver,
            &transceiver,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub(crate) fn controller(&self) -> Option<WebRtcController> {
        self.controller.borrow().clone()
    }

    /// The backend's transceivers after a negotiation step: mids, directions, the ones a remote
    /// offer added, then `track` for each that starts receiving.
    fn on_transceivers(&self, cx: &mut JSContext, states: Vec<TransceiverState>) {
        if self.closed.get() {
            return;
        }
        let global = self.global();
        let mut fire = vec![];
        for st in states {
            let existing = self
                .transceivers
                .borrow()
                .iter()
                .find(|t| t.id() == st.id)
                .map(|t| DomRoot::from_ref(&**t));
            let t = match existing {
                Some(t) => t,
                None if st.added_by_remote => {
                    let track = MediaStreamTrack::new_remote(cx, &global, st.receiver_track, st.kind);
                    let receiver = RTCRtpReceiver::new(cx, &global, &track);
                    let sender = RTCRtpSender::new(cx, &global, None);
                    let t = RTCRtpTransceiver::new(
                        cx,
                        &global,
                        self,
                        st.id,
                        RTCRtpTransceiverDirection::Recvonly,
                        &sender,
                        &receiver,
                    );
                    self.transceivers.borrow_mut().push(Dom::from_ref(&*t));
                    t
                },
                None => continue,
            };
            t.update(st.mid, st.direction, st.current_direction);
            if st.fire_track {
                fire.push(t);
            }
        }
        for t in fire {
            let receiver = t.receiver();
            let track = receiver.Track();
            let event = RTCTrackEvent::new(
                cx,
                global.as_window(),
                atom!("track"),
                false,
                false,
                &track,
                &receiver,
                &t,
            );
            event.upcast::<Event>().fire(cx, self.upcast());
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#rtcpeerconnectionstate-enum>
    fn update_connection_state(&self, cx: &mut JSContext, state: PeerConnectionState) {
        if self.closed.get() {
            return;
        }
        let state = match state {
            PeerConnectionState::New => RTCPeerConnectionState::New,
            PeerConnectionState::Connecting => RTCPeerConnectionState::Connecting,
            PeerConnectionState::Connected => RTCPeerConnectionState::Connected,
            PeerConnectionState::Disconnected => RTCPeerConnectionState::Disconnected,
            PeerConnectionState::Failed => RTCPeerConnectionState::Failed,
            PeerConnectionState::Closed => RTCPeerConnectionState::Closed,
        };
        if state == self.connection_state.get() {
            return;
        }
        self.connection_state.set(state);
        let event = Event::new(
            cx,
            &self.global(),
            Atom::from("connectionstatechange"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    /// `addTransceiver` and `addTrack`: the DOM objects at once, the backend told after.
    fn add_transceiver(
        &self,
        cx: &mut JSContext,
        kind: MediaStreamType,
        track: Option<&MediaStreamTrack>,
        direction: RTCRtpTransceiverDirection,
    ) -> DomRoot<RTCRtpTransceiver> {
        let global = self.global();
        // The receiver's track exists from the start (muted until media arrives): a live
        // source the backend fills with the decoded remote audio.
        let (recv_id, recv_src) = live::create_audio_source(
            AudioFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            "remote audio",
        );
        // Muted from the start, before the track watches it (the backend's own set_muted(true) is
        // then no change, so no stray `mute` event).
        recv_src.set_muted(true);
        let recv_track = MediaStreamTrack::new_remote(cx, &global, recv_id, kind);
        let receiver = RTCRtpReceiver::new(cx, &global, &recv_track);
        let sender = RTCRtpSender::new(cx, &global, track);
        let id = TransceiverId::new();
        let t = RTCRtpTransceiver::new(cx, &global, self, id, direction, &sender, &receiver);
        self.transceivers.borrow_mut().push(Dom::from_ref(&*t));
        if let Some(c) = self.controller.borrow().as_ref() {
            c.add_transceiver(
                id,
                kind,
                rtcrtptransceiver::from_dom(direction),
                track.map(|t| t.id()),
                recv_src,
                recv_id,
            );
        }
        t
    }

    fn on_data_channel_event(
        &self,
        cx: &mut CurrentRealm,
        channel_id: DataChannelId,
        event: DataChannelEvent,
    ) {
        if self.closed.get() {
            return;
        }

        match event {
            DataChannelEvent::NewChannel | DataChannelEvent::NewRemote(_) => {
                // The remote channel's label and parameters, when the backend knows them.
                let (label, init) = match event {
                    DataChannelEvent::NewRemote(i) => {
                        let mut d = RTCDataChannelInit::empty();
                        d.ordered = i.ordered;
                        d.maxPacketLifeTime = i.max_packet_life_time;
                        d.maxRetransmits = i.max_retransmits;
                        d.protocol = USVString::from(i.protocol);
                        d.negotiated = i.negotiated;
                        d.id = i.id;
                        (i.label, d)
                    },
                    _ => (String::new(), RTCDataChannelInit::empty()),
                };
                let Ok(channel) = RTCDataChannel::new(
                    cx,
                    &self.global(),
                    self,
                    USVString::from(label),
                    &init,
                    Some(channel_id),
                ) else {
                    warn!("webrtc: could not set up remote data channel {channel_id:?}");
                    return;
                };

                let event = RTCDataChannelEvent::new(
                    cx,
                    self.global().as_window(),
                    atom!("datachannel"),
                    false,
                    false,
                    &channel,
                );
                event.upcast::<Event>().fire(cx, self.upcast());
            },
            _ => {
                let channel: DomRoot<RTCDataChannel> =
                    if let Some(channel) = self.data_channels.borrow().get(&channel_id) {
                        DomRoot::from_ref(&**channel)
                    } else {
                        warn!(
                            "Got an event for an unregistered data channel {:?}",
                            channel_id
                        );
                        return;
                    };

                match event {
                    DataChannelEvent::Open => channel.on_open(cx),
                    DataChannelEvent::Close => channel.on_close(cx),
                    DataChannelEvent::Error(error) => channel.on_error(cx, error),
                    DataChannelEvent::OnMessage(message) => channel.on_message(cx, message),
                    DataChannelEvent::StateChange(state) => channel.on_state_change(cx, state),
                    DataChannelEvent::BufferedAmount { queued, accepted } => {
                        channel.on_buffered_amount(cx, queued, accepted)
                    },
                    DataChannelEvent::NewChannel | DataChannelEvent::NewRemote(_) => unreachable!(),
                }
            },
        };
    }

    pub(crate) fn register_data_channel(&self, id: DataChannelId, channel: &RTCDataChannel) {
        if self
            .data_channels
            .borrow_mut()
            .insert(id, Dom::from_ref(channel))
            .is_some()
        {
            warn!("Data channel already registered {:?}", id);
        }
    }

    pub(crate) fn unregister_data_channel(&self, id: &DataChannelId) {
        self.data_channels.borrow_mut().remove(id);
    }

    /// <https://www.w3.org/TR/webrtc/#update-ice-gathering-state>
    fn update_gathering_state(&self, cx: &mut JSContext, state: GatheringState) {
        // step 1
        if self.closed.get() {
            return;
        }

        // step 2 (state derivation already done by gstreamer)
        let state: RTCIceGatheringState = state.convert();

        // step 3
        if state == self.gathering_state.get() {
            return;
        }

        // step 4
        self.gathering_state.set(state);

        // step 5
        let event = Event::new(
            cx,
            &self.global(),
            atom!("icegatheringstatechange"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());

        // step 6
        if state == RTCIceGatheringState::Complete {
            let event = RTCPeerConnectionIceEvent::new(
                cx,
                self.global().as_window(),
                atom!("icecandidate"),
                None,
                None,
                true,
            );
            event.upcast::<Event>().fire(cx, self.upcast());
        }
    }

    /// <https://www.w3.org/TR/webrtc/#update-ice-connection-state>
    fn update_ice_connection_state(&self, cx: &mut JSContext, state: IceConnectionState) {
        // step 1
        if self.closed.get() {
            return;
        }

        // step 2 (state derivation already done by gstreamer)
        let state: RTCIceConnectionState = state.convert();

        // step 3
        if state == self.ice_connection_state.get() {
            return;
        }

        // step 4
        self.ice_connection_state.set(state);

        // step 5
        let event = Event::new(
            cx,
            &self.global(),
            atom!("iceconnectionstatechange"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    fn update_signaling_state(&self, cx: &mut JSContext, state: SignalingState) {
        if self.closed.get() {
            return;
        }

        let state: RTCSignalingState = state.convert();

        if state == self.signaling_state.get() {
            return;
        }

        self.signaling_state.set(state);

        let event = Event::new(
            cx,
            &self.global(),
            atom!("signalingstatechange"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    /// The operations chain (webrtc-pc "chain an operation"), as far as the backend needs it:
    /// createOffer/createAnswer, setLocal/RemoteDescription and addIceCandidate reach the backend
    /// from a queued task, in call order, so what the page does synchronously after the call
    /// (addTrack, addTransceiver, direction, createDataChannel) is in place first, as in browsers
    /// (WPT: addTrack while sRD(offer) is pending takes the offer's m-line).
    fn chain(&self, op: Box<dyn FnOnce(&RTCPeerConnection) + Send>) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .networking_task_source()
            .queue(task!(rtc_operation: move || {
                let this = this.root();
                if !this.closed.get() {
                    op(&this);
                }
            }));
    }

    /// createOffer / createAnswer: each call resolves with the backend's description, or
    /// rejects with its error.
    fn create_description(&self, ty: SdpType, p: &RootedPromise) {
        let promise = TrustedPromise::new(p);
        self.chain(Box::new(move |this| this.create_description_now(ty, promise)));
    }

    fn create_description_now(&self, ty: SdpType, promise: TrustedPromise) {
        let task_source = self
            .global()
            .task_manager()
            .networking_task_source()
            .to_sendable();
        self.controller
            .borrow()
            .as_ref()
            .unwrap()
            .create_description(
                ty,
                Box::new(move |r| {
                    task_source.queue(task!(description_created: move |cx| {
                        let promise = promise.root(cx);
                        match r {
                            Ok(desc) => {
                                let init: RTCSessionDescriptionInit = desc.convert();
                                promise.resolve_native(cx, &init);
                            },
                            Err(e) => promise.reject_error(cx, description_error(e)),
                        }
                    }));
                }),
            );
    }

    /// setLocalDescription / setRemoteDescription.
    fn set_description(&self, which: DescriptionType, desc: SessionDescription, p: &RootedPromise) {
        let promise = TrustedPromise::new(p);
        self.chain(Box::new(move |this| this.set_description_now(which, desc, promise)));
    }

    fn set_description_now(&self, which: DescriptionType, desc: SessionDescription, promise: TrustedPromise) {
        let this = Trusted::new(self);
        let task_source = self
            .global()
            .task_manager()
            .networking_task_source()
            .to_sendable();
        self.controller.borrow().as_ref().unwrap().set_description(
            which,
            desc.clone(),
            Box::new(move |r| {
                task_source.queue(task!(description_set: move |cx| {
                    let this = this.root();
                    let promise = promise.root(cx);
                    if let Err(e) = r {
                        promise.reject_error(cx, description_error(e));
                        return;
                    }
                    let desc = desc.convert();
                    let desc = RTCSessionDescription::new(
                        cx,
                        this.global().as_window(),
                        None,
                        desc.type_,
                        desc.sdp,
                    );
                    match which {
                        DescriptionType::Local => this.local_description.set(Some(&desc)),
                        DescriptionType::Remote => this.remote_description.set(Some(&desc)),
                    }
                    promise.resolve_native(cx, &());
                }));
            }),
        );
    }
}

/// The backend's error text starts with the DOMException name when it has one.
fn description_error(e: String) -> Error {
    if e.starts_with("InvalidStateError") {
        Error::InvalidState(Some(e))
    } else if e.starts_with("InvalidModificationError") {
        Error::InvalidModification(Some(e))
    } else {
        Error::Operation(Some(e))
    }
}

/// getStats(): a Map of stats id to a plain stats object, as RTCStatsReport is.
#[expect(unsafe_code)]
fn resolve_stats(cx: &mut JSContext, promise: &Promise, stats: Vec<RtpStats>) {
    let mut realm = enter_auto_realm(cx, promise);
    let cx = &mut realm.current_realm();
    rooted!(&in(cx) let map = unsafe { NewMapObject(cx) });
    if map.is_null() {
        promise.reject_error(cx, Error::Operation(None));
        return;
    }
    for st in stats {
        let json = stats_json(&st);
        let json: Vec<u16> = json.encode_utf16().collect();
        rooted!(&in(cx) let mut value = UndefinedValue());
        // SAFETY: a well-formed JSON object made just above.
        if !unsafe { JS_ParseJSON(cx, json.as_ptr(), json.len() as u32, value.handle_mut()) } {
            continue;
        }
        rooted!(&in(cx) let mut key = UndefinedValue());
        st.id.to_jsval(cx, key.handle_mut());
        // SAFETY: the map and both values are rooted.
        unsafe { MapSet(cx, map.handle(), key.handle(), value.handle()) };
    }
    rooted!(&in(cx) let value = ObjectValue(map.get()));
    promise.resolve(cx, value.handle());
}

fn stats_json(st: &RtpStats) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    if st.type_ != "inbound-rtp" && st.type_ != "outbound-rtp" {
        return format!(
            "{{\"id\":\"{}\",\"type\":\"{}\",\"timestamp\":{}{}}}",
            esc(&st.id),
            st.type_,
            st.timestamp,
            st.extra
        );
    }
    let mut v = format!(
        "{{\"id\":\"{}\",\"type\":\"{}\",\"kind\":\"{}\",\"timestamp\":{},\"ssrc\":{}",
        esc(&st.id),
        st.type_,
        st.kind,
        st.timestamp,
        st.ssrc
    );
    if let Some(mid) = &st.mid {
        v += &format!(",\"mid\":\"{}\"", esc(mid));
    }
    if st.type_ == "inbound-rtp" {
        v += &format!(
            ",\"bytesReceived\":{},\"packetsReceived\":{},\"packetsLost\":{},\"jitter\":{},\"audioLevel\":{}",
            st.bytes, st.packets, st.packets_lost, st.jitter, st.audio_level
        );
    } else {
        v += &format!(",\"bytesSent\":{},\"packetsSent\":{}", st.bytes, st.packets);
        if let Some(rtt) = st.round_trip_time {
            v += &format!(",\"roundTripTime\":{rtt}");
        }
    }
    v + "}"
}

impl RTCPeerConnectionMethods<crate::DomTypeHolder> for RTCPeerConnection {
    /// <https://w3c.github.io/webrtc-pc/#dom-peerconnection>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        config: &RTCConfiguration,
    ) -> Fallible<DomRoot<RTCPeerConnection>> {
        Ok(RTCPeerConnection::new(cx, window, proto, config))
    }

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-icecandidate
    event_handler!(icecandidate, GetOnicecandidate, SetOnicecandidate);

    // https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-ontrack
    event_handler!(track, GetOntrack, SetOntrack);

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-iceconnectionstatechange
    event_handler!(
        iceconnectionstatechange,
        GetOniceconnectionstatechange,
        SetOniceconnectionstatechange
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-icegatheringstatechange
    event_handler!(
        icegatheringstatechange,
        GetOnicegatheringstatechange,
        SetOnicegatheringstatechange
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-onnegotiationneeded
    event_handler!(
        negotiationneeded,
        GetOnnegotiationneeded,
        SetOnnegotiationneeded
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-signalingstatechange
    event_handler!(
        signalingstatechange,
        GetOnsignalingstatechange,
        SetOnsignalingstatechange
    );

    // https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-ondatachannel
    event_handler!(datachannel, GetOndatachannel, SetOndatachannel);

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addicecandidate>
    fn AddIceCandidate(
        &self,
        current_realm: &mut CurrentRealm,
        candidate: &RTCIceCandidateInit,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        // Step 4: only a non-empty candidate needs sdpMid or sdpMLineIndex. addIceCandidate(null) or
        // {candidate: ""} is end-of-candidates and resolves (the backend ignores an empty line).
        if !candidate.candidate.is_empty() &&
            candidate.sdpMid.is_none() &&
            candidate.sdpMLineIndex.is_none()
        {
            p.reject_error(
                current_realm,
                Error::Type(c"one of sdpMid and sdpMLineIndex must be set".to_owned()),
            );
            return p;
        }

        // On the operations chain (after a description set just before it). The backend bundles every
        // m-line on one transport, so an sdpMid without an index needs no lookup.
        let c = IceCandidate {
            sdp_mline_index: candidate.sdpMLineIndex.unwrap_or(0) as u32,
            candidate: candidate.candidate.to_string(),
        };
        self.chain(Box::new(move |this| {
            if let Some(ctl) = this.controller.borrow().as_ref() {
                ctl.add_ice_candidate(c);
            }
        }));

        // XXXManishearth add_ice_candidate should have a callback
        p.resolve_native(current_realm, &());
        p
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-createoffer>
    fn CreateOffer(
        &self,
        current_realm: &mut CurrentRealm,
        _options: &RTCOfferOptions,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        if self.closed.get() {
            p.reject_error(current_realm, Error::InvalidState(None));
            return p;
        }
        self.create_description(SdpType::Offer, &p);
        p
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-createoffer>
    fn CreateAnswer(
        &self,
        current_realm: &mut CurrentRealm,
        _options: &RTCAnswerOptions,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        if self.closed.get() {
            p.reject_error(current_realm, Error::InvalidState(None));
            return p;
        }
        self.create_description(SdpType::Answer, &p);
        p
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-localdescription>
    fn GetLocalDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.local_description.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-remotedescription>
    fn GetRemoteDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.remote_description.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-setlocaldescription>
    fn SetLocalDescription(
        &self,
        current_realm: &mut CurrentRealm,
        desc: &RTCSessionDescriptionInit,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        if self.closed.get() {
            p.reject_error(current_realm, Error::InvalidState(None));
            return p;
        }
        self.set_description(DescriptionType::Local, desc.convert(), &p);
        p
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-setremotedescription>
    fn SetRemoteDescription(
        &self,
        current_realm: &mut CurrentRealm,
        desc: &RTCSessionDescriptionInit,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        if self.closed.get() {
            p.reject_error(current_realm, Error::InvalidState(None));
            return p;
        }
        self.set_description(DescriptionType::Remote, desc.convert(), &p);
        p
    }

    /// <https://w3c.github.io/webrtc-pc/#legacy-interface-extensions>
    fn AddStream(&self, stream: &MediaStream) {
        for track in &*stream.get_tracks() {
            self.controller
                .borrow()
                .as_ref()
                .unwrap()
                .add_stream(&track.id());
        }
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-icegatheringstate>
    fn IceGatheringState(&self) -> RTCIceGatheringState {
        self.gathering_state.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-iceconnectionstate>
    fn IceConnectionState(&self) -> RTCIceConnectionState {
        self.ice_connection_state.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-signalingstate>
    fn SignalingState(&self) -> RTCSignalingState {
        self.signaling_state.get()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-close>
    fn Close(&self, cx: &mut JSContext) {
        // Step 1
        if self.closed.get() {
            return;
        }
        // Step 2
        self.closed.set(true);

        // Step 4
        self.signaling_state.set(RTCSignalingState::Closed);

        // Step 5 handled by backend
        self.controller.borrow_mut().as_ref().unwrap().quit();

        // Step 6
        for val in self.data_channels.borrow().values() {
            val.on_state_change(cx, DataChannelState::Closed);
        }

        // Step 7-10
        // (no current support for transports, etc)

        // Step 7-10: every transceiver is stopped.
        for t in self.transceivers.borrow().iter() {
            t.mark_stopped();
        }

        // Step 11
        self.ice_connection_state.set(RTCIceConnectionState::Closed);

        // Step 12
        self.connection_state.set(RTCPeerConnectionState::Closed);
    }

    /// <https://www.w3.org/TR/webrtc/#dom-peerconnection-createdatachannel>
    fn CreateDataChannel(
        &self,
        cx: &mut JSContext,
        label: USVString,
        init: &RTCDataChannelInit,
    ) -> Fallible<DomRoot<RTCDataChannel>> {
        if self.closed.get() {
            return Err(Error::InvalidState(None));
        }
        RTCDataChannel::new(cx, &self.global(), self, label, init, None)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addtransceiver>
    fn AddTransceiver(
        &self,
        cx: &mut JSContext,
        track_or_kind: MediaStreamTrackOrString,
        init: &RTCRtpTransceiverInit,
    ) -> Fallible<DomRoot<RTCRtpTransceiver>> {
        if self.closed.get() {
            return Err(Error::InvalidState(None));
        }
        let (kind, track) = match track_or_kind {
            MediaStreamTrackOrString::MediaStreamTrack(ref t) => (t.ty(), Some(&**t)),
            MediaStreamTrackOrString::String(ref k) => match String::from(k.clone()).as_str() {
                "audio" => (MediaStreamType::Audio, None),
                "video" => (MediaStreamType::Video, None),
                _ => return Err(Error::Type(c"kind must be audio or video".to_owned())),
            },
        };
        if init.direction == RTCRtpTransceiverDirection::Stopped {
            return Err(Error::Type(
                c"a new transceiver can't be stopped".to_owned(),
            ));
        }
        Ok(self.add_transceiver(cx, kind, track, init.direction))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addtrack>
    fn AddTrack(
        &self,
        cx: &mut JSContext,
        track: &MediaStreamTrack,
    ) -> Fallible<DomRoot<RTCRtpSender>> {
        if self.closed.get() {
            return Err(Error::InvalidState(None));
        }
        if self
            .transceivers
            .borrow()
            .iter()
            .any(|t| t.sender().GetTrack().is_some_and(|s| s.id() == track.id()))
        {
            return Err(Error::InvalidAccess(None));
        }
        // webrtc-pc addTrack step 7: a transceiver of the track's kind that has never sent (one a
        // remote offer made, typically) takes the track, so the answer can send it.
        let reuse = self
            .transceivers
            .borrow()
            .iter()
            .find(|t| t.reusable_for_add_track() && t.receiver().Track().ty() == track.ty())
            .map(|t| DomRoot::from_ref(&**t));
        if let Some(t) = reuse {
            let sender = t.sender();
            sender.set_track(track);
            if let Some(c) = self.controller.borrow().as_ref() {
                c.replace_track(t.id(), Some(track.id()), Box::new(|_| {}));
            }
            t.start_sending();
            return Ok(sender);
        }
        let t = self.add_transceiver(
            cx,
            track.ty(),
            Some(track),
            RTCRtpTransceiverDirection::Sendrecv,
        );
        if let Some(c) = self.controller.borrow().as_ref() {
            c.mark_add_track(t.id());
        }
        Ok(t.sender())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-gettransceivers>
    fn GetTransceivers(&self) -> Vec<DomRoot<RTCRtpTransceiver>> {
        self.transceivers
            .borrow()
            .iter()
            .map(|t| DomRoot::from_ref(&**t))
            .collect()
    }

    fn GetSenders(&self) -> Vec<DomRoot<RTCRtpSender>> {
        self.transceivers
            .borrow()
            .iter()
            .filter(|t| t.Direction() != RTCRtpTransceiverDirection::Stopped)
            .map(|t| t.sender())
            .collect()
    }

    fn GetReceivers(&self) -> Vec<DomRoot<RTCRtpReceiver>> {
        self.transceivers
            .borrow()
            .iter()
            .filter(|t| t.Direction() != RTCRtpTransceiverDirection::Stopped)
            .map(|t| t.receiver())
            .collect()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-connectionstate>
    fn ConnectionState(&self) -> RTCPeerConnectionState {
        self.connection_state.get()
    }

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-onconnectionstatechange
    event_handler!(
        connectionstatechange,
        GetOnconnectionstatechange,
        SetOnconnectionstatechange
    );

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-getstats>: inbound-rtp and
    /// outbound-rtp per transceiver (the selector is ignored).
    fn GetStats(
        &self,
        current_realm: &mut CurrentRealm,
        _selector: Option<&MediaStreamTrack>,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(current_realm);
        let Some(controller) = self.controller() else {
            p.reject_error(current_realm, Error::InvalidState(None));
            return p;
        };
        let promise = TrustedPromise::new(&p);
        let task_source = self
            .global()
            .task_manager()
            .networking_task_source()
            .to_sendable();
        controller.get_stats(Box::new(move |stats| {
            task_source.queue(task!(stats_ready: move |cx| {
                let promise = promise.root(cx);
                resolve_stats(cx, &promise, stats);
            }));
        }));
        p
    }
}

impl Convert<RTCSessionDescriptionInit> for SessionDescription {
    fn convert(self) -> RTCSessionDescriptionInit {
        let type_ = match self.type_ {
            SdpType::Answer => RTCSdpType::Answer,
            SdpType::Offer => RTCSdpType::Offer,
            SdpType::Pranswer => RTCSdpType::Pranswer,
            SdpType::Rollback => RTCSdpType::Rollback,
        };
        RTCSessionDescriptionInit {
            type_,
            sdp: self.sdp.into(),
        }
    }
}

impl Convert<SessionDescription> for &RTCSessionDescriptionInit {
    fn convert(self) -> SessionDescription {
        let type_ = match self.type_ {
            RTCSdpType::Answer => SdpType::Answer,
            RTCSdpType::Offer => SdpType::Offer,
            RTCSdpType::Pranswer => SdpType::Pranswer,
            RTCSdpType::Rollback => SdpType::Rollback,
        };
        SessionDescription {
            type_,
            sdp: self.sdp.to_string(),
        }
    }
}

impl Convert<RTCIceGatheringState> for GatheringState {
    fn convert(self) -> RTCIceGatheringState {
        match self {
            GatheringState::New => RTCIceGatheringState::New,
            GatheringState::Gathering => RTCIceGatheringState::Gathering,
            GatheringState::Complete => RTCIceGatheringState::Complete,
        }
    }
}

impl Convert<RTCIceConnectionState> for IceConnectionState {
    fn convert(self) -> RTCIceConnectionState {
        match self {
            IceConnectionState::New => RTCIceConnectionState::New,
            IceConnectionState::Checking => RTCIceConnectionState::Checking,
            IceConnectionState::Connected => RTCIceConnectionState::Connected,
            IceConnectionState::Completed => RTCIceConnectionState::Completed,
            IceConnectionState::Disconnected => RTCIceConnectionState::Disconnected,
            IceConnectionState::Failed => RTCIceConnectionState::Failed,
            IceConnectionState::Closed => RTCIceConnectionState::Closed,
        }
    }
}

impl Convert<RTCSignalingState> for SignalingState {
    fn convert(self) -> RTCSignalingState {
        match self {
            SignalingState::Stable => RTCSignalingState::Stable,
            SignalingState::HaveLocalOffer => RTCSignalingState::Have_local_offer,
            SignalingState::HaveRemoteOffer => RTCSignalingState::Have_remote_offer,
            SignalingState::HaveLocalPranswer => RTCSignalingState::Have_local_pranswer,
            SignalingState::HaveRemotePranswer => RTCSignalingState::Have_remote_pranswer,
            SignalingState::Closed => RTCSignalingState::Closed,
        }
    }
}

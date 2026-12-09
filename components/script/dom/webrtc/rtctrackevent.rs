/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::{HandleObject, MutableHandleValue};
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::Event_Binding::EventMethods;
use crate::dom::bindings::codegen::Bindings::RTCTrackEventBinding::{self, RTCTrackEventMethods};
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::utils::to_frozen_array;
use crate::dom::mediastream::MediaStream;
use crate::dom::event::Event;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::rtcrtpreceiver::RTCRtpReceiver;
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct RTCTrackEvent {
    event: Event,
    track: Dom<MediaStreamTrack>,
    receiver: Dom<RTCRtpReceiver>,
    transceiver: Dom<RTCRtpTransceiver>,
    streams: Vec<Dom<MediaStream>>,
}

impl RTCTrackEvent {
    fn new_inherited(
        track: &MediaStreamTrack,
        receiver: &RTCRtpReceiver,
        transceiver: &RTCRtpTransceiver,
        streams: &[DomRoot<MediaStream>],
    ) -> RTCTrackEvent {
        RTCTrackEvent {
            event: Event::new_inherited(),
            track: Dom::from_ref(track),
            receiver: Dom::from_ref(receiver),
            transceiver: Dom::from_ref(transceiver),
            streams: streams.iter().map(|s| Dom::from_ref(&**s)).collect(),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        window: &Window,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        track: &MediaStreamTrack,
        receiver: &RTCRtpReceiver,
        transceiver: &RTCRtpTransceiver,
    ) -> DomRoot<RTCTrackEvent> {
        // The backend's track event: the track in one remote stream (its msid's stream).
        let stream = MediaStream::new(cx, window.upcast());
        stream.add_track(track);
        Self::new_with_proto(
            cx,
            window,
            None,
            type_,
            bubbles,
            cancelable,
            track,
            receiver,
            transceiver,
            &[stream],
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut js::context::JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        track: &MediaStreamTrack,
        receiver: &RTCRtpReceiver,
        transceiver: &RTCRtpTransceiver,
        streams: &[DomRoot<MediaStream>],
    ) -> DomRoot<RTCTrackEvent> {
        let trackevent = reflect_dom_object_with_proto(
            cx,
            Box::new(RTCTrackEvent::new_inherited(track, receiver, transceiver, streams)),
            window,
            proto,
        );
        {
            let event = trackevent.upcast::<Event>();
            event.init_event(type_, bubbles, cancelable);
        }
        trackevent
    }
}

impl RTCTrackEventMethods<crate::DomTypeHolder> for RTCTrackEvent {
    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-constructor>
    fn Constructor(
        cx: &mut js::context::JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &RTCTrackEventBinding::RTCTrackEventInit,
    ) -> Fallible<DomRoot<RTCTrackEvent>> {
        Ok(RTCTrackEvent::new_with_proto(
            cx,
            window,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
            &init.track,
            &init.receiver,
            &init.transceiver,
            &init.streams,
        ))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-streams>
    fn Streams(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        let streams: Vec<DomRoot<MediaStream>> = self.streams.iter().map(|s| DomRoot::from_ref(&**s)).collect();
        to_frozen_array(cx, streams.as_slice(), retval)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtctrackevent-track>
    fn Track(&self) -> DomRoot<MediaStreamTrack> {
        DomRoot::from_ref(&*self.track)
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn Receiver(&self) -> DomRoot<RTCRtpReceiver> {
        DomRoot::from_ref(&*self.receiver)
    }

    fn Transceiver(&self) -> DomRoot<RTCRtpTransceiver> {
        DomRoot::from_ref(&*self.transceiver)
    }

    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::ptr;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::CustomAutoRooterGuard;
use js::typedarray::{ArrayBuffer, ArrayBufferU8, ArrayBufferView};
use script_bindings::cell::DomRefCell;
use script_bindings::match_domstring_ascii;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::weakref::WeakRef;
use servo_constellation_traits::BlobImpl;
use servo_media::webrtc::{
    DataChannelId, DataChannelInit, DataChannelMessage, DataChannelState, WebRtcError,
};

use crate::conversions::Convert;
use crate::dom::bindings::buffer_source::create_buffer_source;
use crate::dom::bindings::codegen::Bindings::RTCDataChannelBinding::{
    RTCDataChannelInit, RTCDataChannelMethods, RTCDataChannelState,
};
use crate::dom::bindings::codegen::Bindings::RTCErrorBinding::{RTCErrorDetailType, RTCErrorInit};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::blob::Blob;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::messageevent::MessageEvent;
use crate::dom::rtcerror::RTCError;
use crate::dom::rtcerrorevent::RTCErrorEvent;
use crate::dom::rtcpeerconnection::RTCPeerConnection;

#[derive(JSTraceable, MallocSizeOf)]
struct DroppableRTCDataChannel {
    #[ignore_malloc_size_of = "defined in servo-media"]
    servo_media_id: DataChannelId,
    peer_connection: WeakRef<RTCPeerConnection>,
}

impl DroppableRTCDataChannel {
    fn new(peer_connection: WeakRef<RTCPeerConnection>, servo_media_id: DataChannelId) -> Self {
        DroppableRTCDataChannel {
            servo_media_id,
            peer_connection,
        }
    }

    pub(crate) fn get_servo_media_id(&self) -> DataChannelId {
        self.servo_media_id
    }
}

impl Drop for DroppableRTCDataChannel {
    fn drop(&mut self) {
        if let Some(root) = self.peer_connection.root() {
            root.unregister_data_channel(&self.get_servo_media_id());
        }
    }
}

#[dom_struct]
pub(crate) struct RTCDataChannel {
    eventtarget: EventTarget,
    label: USVString,
    ordered: bool,
    max_packet_life_time: Option<u16>,
    max_retransmits: Option<u16>,
    protocol: USVString,
    negotiated: bool,
    id: Option<u16>,
    ready_state: Cell<RTCDataChannelState>,
    /// bufferedAmount: grown by send(), set from the backend as SCTP drains.
    buffered_amount: Cell<u32>,
    /// Bytes given to the backend by send() in all (bufferedAmount = backend queue + sent - accepted).
    sent_total: Cell<u64>,
    buffered_amount_low_threshold: Cell<u32>,
    binary_type: DomRefCell<DOMString>,
    peer_connection: Dom<RTCPeerConnection>,
    droppable: DroppableRTCDataChannel,
}

impl RTCDataChannel {
    pub(crate) fn new_inherited(
        peer_connection: &RTCPeerConnection,
        label: USVString,
        options: &RTCDataChannelInit,
        servo_media_id: Option<DataChannelId>,
    ) -> Fallible<RTCDataChannel> {
        let mut init: DataChannelInit = options.convert();
        init.label = label.0.clone();

        // The backend may refuse (or be gone): the page gets an OperationError, never a dead script thread.
        let servo_media_id = match servo_media_id {
            Some(id) => id,
            None => peer_connection
                .get_webrtc_controller()
                .borrow()
                .as_ref()
                .and_then(|c| c.create_data_channel(init))
                .ok_or(Error::Operation(None))?,
        };

        Ok(RTCDataChannel {
            eventtarget: EventTarget::new_inherited(),
            label,
            ordered: options.ordered,
            max_packet_life_time: options.maxPacketLifeTime,
            max_retransmits: options.maxRetransmits,
            protocol: options.protocol.clone(),
            negotiated: options.negotiated,
            id: options.id,
            ready_state: Cell::new(RTCDataChannelState::Connecting),
            buffered_amount: Cell::new(0),
            sent_total: Cell::new(0),
            buffered_amount_low_threshold: Cell::new(0),
            binary_type: DomRefCell::new(DOMString::from_static("arraybuffer")),
            peer_connection: Dom::from_ref(peer_connection),
            droppable: DroppableRTCDataChannel::new(WeakRef::new(peer_connection), servo_media_id),
        })
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        peer_connection: &RTCPeerConnection,
        label: USVString,
        options: &RTCDataChannelInit,
        servo_media_id: Option<DataChannelId>,
    ) -> Fallible<DomRoot<RTCDataChannel>> {
        let rtc_data_channel = reflect_dom_object(
            cx,
            Box::new(RTCDataChannel::new_inherited(
                peer_connection,
                label,
                options,
                servo_media_id,
            )?),
            global,
        );

        peer_connection
            .register_data_channel(rtc_data_channel.get_servo_media_id(), &rtc_data_channel);

        Ok(rtc_data_channel)
    }

    pub(crate) fn get_servo_media_id(&self) -> DataChannelId {
        self.droppable.get_servo_media_id()
    }

    pub(crate) fn on_open(&self, cx: &mut JSContext) {
        let event = Event::new(
            cx,
            &self.global(),
            atom!("open"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    pub(crate) fn on_close(&self, cx: &mut JSContext) {
        let event = Event::new(
            cx,
            &self.global(),
            atom!("close"),
            EventBubbles::DoesNotBubble,
            EventCancelable::NotCancelable,
        );
        event.upcast::<Event>().fire(cx, self.upcast());

        self.peer_connection
            .unregister_data_channel(&self.get_servo_media_id());
    }

    pub(crate) fn on_error(&self, cx: &mut CurrentRealm, error: WebRtcError) {
        let global = self.global();
        let window = global.as_window();
        // The backend marks a transport failure ("sctp-failure: ...", the peer closed the connection).
        let WebRtcError::Backend(ref text) = error;
        let detail = if text.starts_with("sctp-failure") {
            RTCErrorDetailType::Sctp_failure
        } else {
            RTCErrorDetailType::Data_channel_failure
        };
        let init = RTCErrorInit {
            errorDetail: detail,
            httpRequestStatusCode: None,
            receivedAlert: None,
            sctpCauseCode: None,
            sdpLineNumber: None,
            sentAlert: None,
        };
        let message = match error {
            WebRtcError::Backend(message) => DOMString::from(message),
        };
        let error = RTCError::new(cx, window, &init, message);
        let event = RTCErrorEvent::new(cx, window, atom!("error"), false, false, &error);
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    pub(crate) fn on_message(&self, cx: &mut CurrentRealm, channel_message: DataChannelMessage) {
        let global = self.global();
        rooted!(&in(cx) let mut message = UndefinedValue());

        match channel_message {
            DataChannelMessage::Text(text) => {
                text.to_jsval(cx, message.handle_mut());
            },
            DataChannelMessage::Binary(data) => {
                let binary_type = self.binary_type.borrow();
                match_domstring_ascii!(binary_type,
                    "blob" => {
                        let blob = Blob::new(
                            cx,
                            &global,
                            BlobImpl::new_from_bytes(data, String::new()),
                        );
                        blob.to_jsval(cx, message.handle_mut());
                    },
                    "arraybuffer" => {
                        rooted!(&in(cx) let mut array_buffer = ptr::null_mut::<JSObject>());
                        assert!(
                            create_buffer_source::<ArrayBufferU8>(
                                cx,
                                &data,
                                array_buffer.handle_mut()
                            )
                            .is_ok()
                        );
                        (*array_buffer).to_jsval(cx, message.handle_mut());
                    },
                    _ => unreachable!(),
                )
            },
        }

        MessageEvent::dispatch_jsval(
            cx,
            self.upcast(),
            &global,
            message.handle(),
            Some(global.origin().immutable().ascii_serialization().as_ref()),
            None,
            vec![],
        );
    }

    /// The backend's count of bytes not yet sent; `bufferedamountlow` when it falls to the threshold.
    pub(crate) fn on_buffered_amount(&self, cx: &mut JSContext, queued: usize, accepted: u64) {
        let was = self.buffered_amount.get();
        let in_flight = self.sent_total.get().saturating_sub(accepted);
        let now = (queued as u64).saturating_add(in_flight).min(u32::MAX as u64) as u32;
        self.buffered_amount.set(now);
        let t = self.buffered_amount_low_threshold.get();
        if was > t && now <= t {
            let event = Event::new(
                cx,
                &self.global(),
                stylo_atoms::Atom::from("bufferedamountlow"),
                EventBubbles::DoesNotBubble,
                EventCancelable::NotCancelable,
            );
            event.upcast::<Event>().fire(cx, self.upcast());
        }
    }

    pub(crate) fn on_state_change(&self, cx: &mut JSContext, state: DataChannelState) {
        if let DataChannelState::Closing = state {
            let event = Event::new(
                cx,
                &self.global(),
                atom!("closing"),
                EventBubbles::DoesNotBubble,
                EventCancelable::NotCancelable,
            );
            event.upcast::<Event>().fire(cx, self.upcast());
        };
        self.ready_state.set(state.convert());
    }

    fn send(&self, source: &SendSource) -> Fallible<()> {
        if self.ready_state.get() != RTCDataChannelState::Open {
            return Err(Error::InvalidState(None));
        }

        let message = match source {
            SendSource::String(string) => DataChannelMessage::Text(string.0.clone()),
            SendSource::Blob(blob) => {
                DataChannelMessage::Binary(blob.get_bytes().unwrap_or(vec![]))
            },
            SendSource::ArrayBuffer(array) => {
                DataChannelMessage::Binary(array.to_vec().unwrap_or_default())
            },
            SendSource::ArrayBufferView(array) => {
                DataChannelMessage::Binary(array.to_vec().unwrap_or_default())
            },
        };

        let controller = self.peer_connection.get_webrtc_controller().borrow();
        let Some(controller) = controller.as_ref() else {
            return Err(Error::InvalidState(None));
        };
        let len = match &message {
            DataChannelMessage::Text(t) => t.len(),
            DataChannelMessage::Binary(b) => b.len(),
        };
        controller.send_data_channel_message(&self.get_servo_media_id(), message);
        self.sent_total.set(self.sent_total.get() + len as u64);
        self.buffered_amount
            .set(self.buffered_amount.get().saturating_add(len.min(u32::MAX as usize) as u32));

        Ok(())
    }
}

enum SendSource<'a, 'b> {
    String(&'a USVString),
    Blob(&'a Blob),
    ArrayBuffer(CustomAutoRooterGuard<'b, ArrayBuffer>),
    ArrayBufferView(CustomAutoRooterGuard<'b, ArrayBufferView>),
}

impl RTCDataChannelMethods<crate::DomTypeHolder> for RTCDataChannel {
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onopen
    event_handler!(open, GetOnopen, SetOnopen);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onbufferedamountlow
    event_handler!(
        bufferedamountlow,
        GetOnbufferedamountlow,
        SetOnbufferedamountlow
    );
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onerror
    event_handler!(error, GetOnerror, SetOnerror);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onclosing
    event_handler!(closing, GetOnclosing, SetOnclosing);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onclose
    event_handler!(close, GetOnclose, SetOnclose);
    // https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-label>
    fn Label(&self) -> USVString {
        self.label.clone()
    }
    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-ordered>
    fn Ordered(&self) -> bool {
        self.ordered
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-maxpacketlifetime>
    fn GetMaxPacketLifeTime(&self) -> Option<u16> {
        self.max_packet_life_time
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-maxretransmits>
    fn GetMaxRetransmits(&self) -> Option<u16> {
        self.max_retransmits
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-protocol>
    fn Protocol(&self) -> USVString {
        self.protocol.clone()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-negotiated>
    fn Negotiated(&self) -> bool {
        self.negotiated
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-id>
    fn GetId(&self) -> Option<u16> {
        self.id
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-readystate>
    fn ReadyState(&self) -> RTCDataChannelState {
        self.ready_state.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-datachannel-bufferedamount>
    fn BufferedAmount(&self) -> u32 {
        self.buffered_amount.get()
    }

    fn BufferedAmountLowThreshold(&self) -> u32 {
        self.buffered_amount_low_threshold.get()
    }

    fn SetBufferedAmountLowThreshold(&self, value: u32) {
        self.buffered_amount_low_threshold.set(value);
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-close>
    fn Close(&self) {
        let controller = self.peer_connection.get_webrtc_controller().borrow();
        if let Some(controller) = controller.as_ref() {
            controller.close_data_channel(&self.get_servo_media_id());
        }
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-binarytype>
    fn BinaryType(&self) -> DOMString {
        self.binary_type.borrow().clone()
    }

    /// <https://www.w3.org/TR/webrtc/#dom-datachannel-binarytype>
    /// The spec's attribute is the BinaryType enum: any other value is ignored (WPT
    /// RTCDataChannel-binaryType), never an error. (This used to test `!= "blob" || != "arraybuffer"`,
    /// always true, so every `binaryType = "arraybuffer"` threw a SyntaxError.)
    fn SetBinaryType(&self, value: DOMString) -> Fallible<()> {
        if value == "blob" || value == "arraybuffer" {
            *self.binary_type.borrow_mut() = value;
        }
        Ok(())
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send>
    fn Send(&self, data: USVString) -> Fallible<()> {
        self.send(&SendSource::String(&data))
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-1>
    fn Send_(&self, data: &Blob) -> Fallible<()> {
        self.send(&SendSource::Blob(data))
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-2>
    fn Send__(&self, data: CustomAutoRooterGuard<ArrayBuffer>) -> Fallible<()> {
        self.send(&SendSource::ArrayBuffer(data))
    }

    /// <https://www.w3.org/TR/webrtc/#dom-rtcdatachannel-send!overload-3>
    fn Send___(&self, data: CustomAutoRooterGuard<ArrayBufferView>) -> Fallible<()> {
        self.send(&SendSource::ArrayBufferView(data))
    }
}

impl Convert<DataChannelInit> for &RTCDataChannelInit {
    fn convert(self) -> DataChannelInit {
        DataChannelInit {
            label: String::new(),
            id: self.id,
            max_packet_life_time: self.maxPacketLifeTime,
            max_retransmits: self.maxRetransmits,
            negotiated: self.negotiated,
            ordered: self.ordered,
            protocol: self.protocol.to_string(),
        }
    }
}

impl Convert<RTCDataChannelState> for DataChannelState {
    fn convert(self) -> RTCDataChannelState {
        match self {
            DataChannelState::Connecting | DataChannelState::__Unknown(_) => {
                RTCDataChannelState::Connecting
            },
            DataChannelState::Open => RTCDataChannelState::Open,
            DataChannelState::Closing => RTCDataChannelState::Closing,
            DataChannelState::Closed => RTCDataChannelState::Closed,
        }
    }
}

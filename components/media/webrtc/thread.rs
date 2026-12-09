/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::mpsc::{Sender, channel};
use std::thread;

use log::error;
use servo_media_streams::MediaStreamType;

use crate::datachannel::{DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage};
use servo_media_streams::live::AudioSource;

use crate::{
    BundlePolicy, DescriptionType, IceCandidate, MediaStreamId, ResultCallback, RtpDirection,
    RtpStats, SdpType, SessionDescription, TransceiverId, WebRtcBackend, WebRtcControllerBackend,
    WebRtcSignaller,
};

#[derive(Clone)]
/// Entry point for all client webrtc interactions.
pub struct WebRtcController {
    sender: Sender<RtcThreadEvent>,
}

impl WebRtcController {
    pub fn new<T: WebRtcBackend>(signaller: Box<dyn WebRtcSignaller>) -> Self {
        let (sender, receiver) = channel();

        let t = WebRtcController { sender };

        let mut controller = T::construct_webrtc_controller(signaller, t.clone());

        thread::spawn(move || {
            while let Ok(event) = receiver.recv() {
                if !handle_rtc_event(&mut controller, event) {
                    // shut down event loop
                    break;
                }
            }
        });

        t
    }
    pub fn configure(&self, stun_server: String, policy: BundlePolicy) {
        let _ = self
            .sender
            .send(RtcThreadEvent::ConfigureStun(stun_server, policy));
    }
    pub fn set_remote_description(
        &self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let _ = self
            .sender
            .send(RtcThreadEvent::SetRemoteDescription(desc, cb));
    }
    pub fn set_local_description(
        &self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let _ = self
            .sender
            .send(RtcThreadEvent::SetLocalDescription(desc, cb));
    }
    pub fn add_ice_candidate(&self, candidate: IceCandidate) {
        let _ = self.sender.send(RtcThreadEvent::AddIceCandidate(candidate));
    }
    pub fn create_offer(&self, cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>) {
        let _ = self.sender.send(RtcThreadEvent::CreateOffer(cb));
    }
    pub fn create_answer(&self, cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>) {
        let _ = self.sender.send(RtcThreadEvent::CreateAnswer(cb));
    }
    pub fn add_stream(&self, stream: &MediaStreamId) {
        let _ = self.sender.send(RtcThreadEvent::AddStream(*stream));
    }
    pub fn create_data_channel(&self, init: DataChannelInit) -> Option<DataChannelId> {
        let (sender, receiver) = channel();
        // None when the backend refuses or its thread is gone (after close): the page gets an error, not a panic.
        self.sender
            .send(RtcThreadEvent::CreateDataChannel(init, sender))
            .ok()?;
        receiver.recv().ok().flatten()
    }
    pub fn send_data_channel_message(&self, id: &DataChannelId, message: DataChannelMessage) {
        let _ = self
            .sender
            .send(RtcThreadEvent::SendDataChannelMessage(*id, message));
    }
    pub fn close_data_channel(&self, id: &DataChannelId) {
        let _ = self.sender.send(RtcThreadEvent::CloseDataChannel(*id));
    }

    pub fn add_transceiver(
        &self,
        id: TransceiverId,
        kind: MediaStreamType,
        direction: RtpDirection,
        send: Option<MediaStreamId>,
        receiver: AudioSource,
        receiver_track: MediaStreamId,
    ) {
        let _ = self.sender.send(RtcThreadEvent::AddTransceiver(
            id,
            kind,
            direction,
            send,
            receiver,
            receiver_track,
        ));
    }
    pub fn set_direction(&self, id: TransceiverId, direction: RtpDirection) {
        let _ = self
            .sender
            .send(RtcThreadEvent::SetDirection(id, direction));
    }
    /// The transceiver was made by addTrack (a remote offer may take it).
    pub fn mark_add_track(&self, id: TransceiverId) {
        let _ = self.sender.send(RtcThreadEvent::MarkAddTrack(id));
    }
    pub fn stop_transceiver(&self, id: TransceiverId) {
        let _ = self.sender.send(RtcThreadEvent::StopTransceiver(id));
    }
    pub fn replace_track(
        &self,
        id: TransceiverId,
        track: Option<MediaStreamId>,
        cb: ResultCallback<()>,
    ) {
        let _ = self
            .sender
            .send(RtcThreadEvent::ReplaceTrack(id, track, cb));
    }
    pub fn get_stats(&self, cb: Box<dyn FnOnce(Vec<RtpStats>) + Send + 'static>) {
        let _ = self.sender.send(RtcThreadEvent::GetStats(cb));
    }
    pub fn set_description(
        &self,
        which: DescriptionType,
        desc: SessionDescription,
        cb: ResultCallback<()>,
    ) {
        let _ = self
            .sender
            .send(RtcThreadEvent::SetDescription(which, desc, cb));
    }
    pub fn create_description(&self, ty: SdpType, cb: ResultCallback<SessionDescription>) {
        let _ = self.sender.send(RtcThreadEvent::CreateDescription(ty, cb));
    }

    /// This should not be invoked by clients
    pub fn internal_event(&self, event: InternalEvent) {
        let _ = self.sender.send(RtcThreadEvent::InternalEvent(event));
    }

    pub fn quit(&self) {
        let _ = self.sender.send(RtcThreadEvent::Quit);
    }
}

pub enum RtcThreadEvent {
    ConfigureStun(String, BundlePolicy),
    SetRemoteDescription(SessionDescription, Box<dyn FnOnce() + Send + 'static>),
    SetLocalDescription(SessionDescription, Box<dyn FnOnce() + Send + 'static>),
    AddIceCandidate(IceCandidate),
    CreateOffer(Box<dyn FnOnce(SessionDescription) + Send + 'static>),
    CreateAnswer(Box<dyn FnOnce(SessionDescription) + Send + 'static>),
    AddStream(MediaStreamId),
    CreateDataChannel(DataChannelInit, Sender<Option<DataChannelId>>),
    CloseDataChannel(DataChannelId),
    SendDataChannelMessage(DataChannelId, DataChannelMessage),
    InternalEvent(InternalEvent),
    AddTransceiver(
        TransceiverId,
        MediaStreamType,
        RtpDirection,
        Option<MediaStreamId>,
        AudioSource,
        MediaStreamId,
    ),
    SetDirection(TransceiverId, RtpDirection),
    MarkAddTrack(TransceiverId),
    StopTransceiver(TransceiverId),
    ReplaceTrack(TransceiverId, Option<MediaStreamId>, ResultCallback<()>),
    GetStats(Box<dyn FnOnce(Vec<RtpStats>) + Send + 'static>),
    SetDescription(DescriptionType, SessionDescription, ResultCallback<()>),
    CreateDescription(SdpType, ResultCallback<SessionDescription>),
    Quit,
}

/// To allow everything to occur on the event loop,
/// the backend may need to send signals to itself
///
/// This is a somewhat leaky abstraction, but we don't
/// plan on having too many backends anyway
pub enum InternalEvent {
    OnNegotiationNeeded,
    OnIceCandidate(IceCandidate),
    OnAddStream(MediaStreamId, MediaStreamType),
    OnDataChannelEvent(DataChannelId, DataChannelEvent),
    DescriptionAdded(
        Box<dyn FnOnce() + Send + 'static>,
        DescriptionType,
        SdpType,
        /* remote offer generation */ u32,
    ),
    UpdateSignalingState,
    UpdateGatheringState,
    UpdateIceConnectionState,
}

pub fn handle_rtc_event(
    controller: &mut dyn WebRtcControllerBackend,
    event: RtcThreadEvent,
) -> bool {
    let result = match event {
        RtcThreadEvent::ConfigureStun(server, policy) => controller.configure(&server, policy),
        RtcThreadEvent::SetRemoteDescription(desc, cb) => {
            controller.set_remote_description(desc, cb)
        },
        RtcThreadEvent::SetLocalDescription(desc, cb) => controller.set_local_description(desc, cb),
        RtcThreadEvent::AddIceCandidate(candidate) => controller.add_ice_candidate(candidate),
        RtcThreadEvent::CreateOffer(cb) => controller.create_offer(cb),
        RtcThreadEvent::CreateAnswer(cb) => controller.create_answer(cb),
        RtcThreadEvent::AddStream(media) => controller.add_stream(&media),
        RtcThreadEvent::CreateDataChannel(init, sender) => controller
            .create_data_channel(&init)
            .map(|id| {
                let _ = sender.send(Some(id));
            })
            .inspect_err(|_| {
                let _ = sender.send(None);
            }),
        RtcThreadEvent::CloseDataChannel(id) => controller.close_data_channel(&id),
        RtcThreadEvent::SendDataChannelMessage(id, message) => {
            controller.send_data_channel_message(&id, &message)
        },
        RtcThreadEvent::InternalEvent(e) => controller.internal_event(e),
        RtcThreadEvent::AddTransceiver(id, kind, dir, send, receiver, track) => {
            controller.add_transceiver(id, kind, dir, send, receiver, track)
        },
        RtcThreadEvent::SetDirection(id, dir) => controller.set_direction(id, dir),
        RtcThreadEvent::MarkAddTrack(id) => controller.mark_add_track(id),
        RtcThreadEvent::StopTransceiver(id) => controller.stop_transceiver(id),
        RtcThreadEvent::ReplaceTrack(id, track, cb) => controller.replace_track(id, track, cb),
        RtcThreadEvent::GetStats(cb) => controller.get_stats(cb),
        RtcThreadEvent::SetDescription(which, desc, cb) => {
            controller.set_description(which, desc, cb)
        },
        RtcThreadEvent::CreateDescription(ty, cb) => controller.create_description(ty, cb),
        RtcThreadEvent::Quit => {
            controller.quit();
            return false;
        },
    };
    if let Err(e) = result {
        error!("WebRTC backend encountered error: {:?}", e);
    }
    true
}

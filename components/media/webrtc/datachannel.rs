/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use uuid::Uuid;

use crate::WebRtcError;

pub type DataChannelId = usize;

#[derive(Debug)]
pub enum DataChannelMessage {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug)]
pub enum DataChannelState {
    Connecting,
    Open,
    Closing,
    Closed,
    __Unknown(i32),
}

pub enum DataChannelEvent {
    NewChannel,
    Open,
    Close,
    Error(WebRtcError),
    OnMessage(DataChannelMessage),
    StateChange(DataChannelState),
    /// A channel the remote side opened, with its parameters (ondatachannel). Backends that only
    /// know the id send NewChannel.
    NewRemote(DataChannelInit),
    /// `bufferedAmount`: `queued` bytes the backend holds unsent, after it took `accepted` bytes in all
    /// from `send()`. The DOM adds what it sent since (sent total - accepted), so back-to-back sends and
    /// a message written and drained between two reports both count right.
    BufferedAmount { queued: usize, accepted: u64 },
}

// https://www.w3.org/TR/webrtc/#dom-rtcdatachannelinit
// plus `label`
pub struct DataChannelInit {
    pub label: String,
    pub ordered: bool,
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub protocol: String,
    pub negotiated: bool,
    pub id: Option<u16>,
}

impl Default for DataChannelInit {
    fn default() -> DataChannelInit {
        DataChannelInit {
            label: Uuid::new_v4().to_string(),
            ordered: true,
            max_packet_life_time: None,
            max_retransmits: None,
            protocol: String::new(),
            negotiated: false,
            id: None,
        }
    }
}

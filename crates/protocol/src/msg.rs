//! Control-plane messages and their framing.
//!
//! Every message on a reliable stream is `u32 little-endian length` followed by
//! that many bytes of [`postcard`]. Lengths above [`MAX_MSG_LEN`] are rejected.

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const MAX_MSG_LEN: usize = 64 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    H264 = 0,
    Hevc = 1,
}

impl Codec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Codec::H264),
            1 => Some(Codec::Hevc),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 0,
}

/// What the client asks the host to stream. The host treats these as upper
/// bounds and reports what it actually chose in [`StreamInfo`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StreamRequest {
    pub codec: Codec,
    /// Maximum encoded width/height in pixels; the display is scaled on the GPU
    /// (preserving aspect ratio) to fit.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// Ceiling for the adaptive bitrate controller.
    pub max_bitrate_kbps: u32,
    pub show_cursor: bool,
    /// Index into the host's display list; `None` means the main display.
    pub display_index: Option<u32>,
}

impl Default for StreamRequest {
    fn default() -> Self {
        Self {
            codec: Codec::H264,
            max_width: 1920,
            max_height: 1200,
            fps: 60,
            max_bitrate_kbps: 20_000,
            show_cursor: true,
            display_index: None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub host_name: String,
    /// False when the host lacks Accessibility permission: video still flows but
    /// input events are discarded.
    pub input_enabled: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MicFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    /// Duration of one packet in microseconds.
    pub frame_us: u32,
}

/// Receiver-side statistics, sent about four times a second. Drives the host's
/// adaptive bitrate.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct ClientReport {
    /// Frames fully reassembled since the previous report.
    pub frames_received: u32,
    /// Frames given up on (incomplete, or undecodable after a gap).
    pub frames_lost: u32,
    /// Id of the newest frame handed to the decoder.
    pub last_frame_id: Option<u32>,
    /// Mean capture→present latency over the interval, microseconds.
    pub latency_us: u32,
}

/// A credential. Serialises as a plain string but never prints its contents, so
/// a message can be logged with `{:?}` without leaking the pairing token.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(pub String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Secret {
    fn from(s: &str) -> Self {
        Secret(s.to_owned())
    }
}

impl From<String> for Secret {
    fn from(s: String) -> Self {
        Secret(s)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Hello { version: u16, token: Secret, client_name: String, request: StreamRequest },
    /// The decoder lost its reference chain; send an IDR as soon as possible.
    RequestKeyframe,
    Ping { client_us: u64 },
    Report(ClientReport),
    /// Mic passthrough is starting (`Some`) or stopping (`None`).
    Mic(Option<MicFormat>),
    Bye,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum HostMsg {
    Welcome { version: u16, info: StreamInfo },
    Rejected { reason: String },
    Pong { client_us: u64, host_us: u64 },
    /// Sent a few times a second. `last_frame_id` lets the client notice that a
    /// whole frame vanished even when the screen has since gone static.
    Heartbeat { last_frame_id: Option<u32>, bitrate_kbps: u32, fps: f32, encode_us: u32 },
    MicStatus { ok: bool, detail: String },
}

#[derive(Debug, thiserror::Error)]
pub enum MsgError {
    #[error("message of {0} bytes exceeds the {MAX_MSG_LEN} byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Codec(#[from] postcard::Error),
}

/// Serialises `msg` with its length prefix.
pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, MsgError> {
    let mut out = vec![0u8; 4];
    out = postcard::to_extend(msg, out)?;
    let len = out.len() - 4;
    if len > MAX_MSG_LEN {
        return Err(MsgError::TooLarge(len));
    }
    out[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(out)
}

/// Deserialises a message body (without the length prefix).
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, MsgError> {
    Ok(postcard::from_bytes(body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{InputEvent, MouseButton};

    #[test]
    fn roundtrip_control() {
        let msg = ClientMsg::Hello {
            version: crate::PROTOCOL_VERSION,
            token: "s3cr3t-pairing-token".into(),
            client_name: "laptop".into(),
            request: StreamRequest::default(),
        };
        assert!(!format!("{msg:?}").contains("s3cr3t"), "the token must not appear in Debug output");
        let bytes = encode(&msg).unwrap();
        let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(len, bytes.len() - 4);
        assert_eq!(decode::<ClientMsg>(&bytes[4..]).unwrap(), msg);
    }

    #[test]
    fn input_events_are_small() {
        let ev = InputEvent::MouseButton { button: MouseButton::Left, pressed: true, x: 0.5, y: 0.25 };
        let bytes = encode(&ev).unwrap();
        assert!(bytes.len() <= 16, "{} bytes", bytes.len());
        assert_eq!(decode::<InputEvent>(&bytes[4..]).unwrap(), ev);
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        assert!(decode::<HostMsg>(&[0xff, 0xff, 0xff]).is_err());
        assert!(decode::<ClientMsg>(&[]).is_err());
    }
}

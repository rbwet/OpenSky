//! The OpenSky host: streams this Mac's screen to one authenticated client and
//! accepts its input and microphone.
#![cfg(target_os = "macos")]

pub mod config;
pub mod input;
pub mod menubar;
pub mod pacer;
pub mod rate;
pub mod server;
pub mod session;
pub mod slot;

use opensky_codec::RateControl;
use opensky_transport::Tuning;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// The real screen, via ScreenCaptureKit.
    Screen,
    /// A synthetic animation; needs no permissions.
    Test,
}

/// Everything the host needs to know, fixed at startup.
pub struct HostConfig {
    pub token: String,
    pub host_name: String,
    pub source: SourceKind,
    /// Native size of the synthetic source.
    pub test_size: (u32, u32),
    /// Make the synthetic source go static after this many frames (to exercise
    /// recovery on a screen that has stopped changing). `None`: runs forever.
    pub test_frame_limit: Option<u32>,
    pub rate_control: RateControl,
    pub min_bitrate_bps: u32,
    pub start_bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub max_fps: u32,
    /// ScreenCaptureKit queue depth.
    pub queue_depth: u32,
    /// Periodic keyframes; `None` means on demand only.
    pub keyframe_interval_s: Option<u32>,
    pub allow_input: bool,
    pub allow_mic: bool,
    /// Substring of the output device the client's microphone is played into.
    pub mic_device: String,
    pub mic_buffer_us: u32,
    pub tuning: Tuning,
    /// Called with every input event received from the client, before it is
    /// injected. For diagnostics and tests; `None` in normal operation.
    pub input_observer: Option<InputObserver>,
}

/// See [`HostConfig::input_observer`].
pub type InputObserver = Arc<dyn Fn(&opensky_protocol::input::InputEvent) + Send + Sync>;

/// Live numbers about the connected client, for the menu bar and logs.
#[derive(Debug, Clone, Default)]
pub struct ClientStatus {
    pub name: String,
    pub addr: String,
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub encode_ms: f32,
    pub rtt_ms: f32,
    /// Capture→present latency as measured by the client.
    pub latency_ms: f32,
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub listening: String,
    pub client: Option<ClientStatus>,
}

pub type SharedStatus = Arc<parking_lot::Mutex<Status>>;

//! Hardware video encode / decode.
//!
//! The only backend today is VideoToolbox (macOS). Both directions keep pixels on
//! the GPU: the encoder consumes IOSurface-backed `CVPixelBuffer`s straight from
//! capture, and the decoder emits IOSurface-backed buffers the compositor can
//! scan out directly.

pub use opensky_protocol::msg::Codec;

#[cfg(target_os = "macos")]
mod vt_decoder;
#[cfg(target_os = "macos")]
mod vt_encoder;

#[cfg(target_os = "macos")]
pub use vt_decoder::{DecodeError, Decoder};
#[cfg(target_os = "macos")]
pub use vt_encoder::{EncodeError, EncodedFrame, Encoder, EncoderConfig, FrameTimes, RateControl};

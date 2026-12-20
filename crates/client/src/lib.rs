//! The OpenSky client: connects to a host, hardware-decodes and presents its
//! screen, and sends back input and (optionally) the microphone.
//!
//! The windowing shell lives in the binary; everything here is headless so it
//! can be driven by tests.

pub mod input_queue;
pub mod keys;
pub mod known_hosts;
pub mod stats;
pub mod view;

#[cfg(target_os = "macos")]
pub mod present_mac;
#[cfg(target_os = "macos")]
pub mod selfshot;
#[cfg(target_os = "macos")]
pub mod session;

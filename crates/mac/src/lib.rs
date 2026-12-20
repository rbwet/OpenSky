//! Minimal hand-written FFI for the Apple C frameworks OpenSky needs, plus a few
//! RAII helpers. Only the symbols we actually call are declared; the signatures
//! mirror the public SDK headers.
//!
//! Everything here is macOS-only. The crate compiles to nothing elsewhere so that
//! cross-platform crates can depend on it behind `cfg(target_os = "macos")`.
#![cfg(target_os = "macos")]
#![allow(non_upper_case_globals, non_snake_case, non_camel_case_types)]

pub mod cf;
pub mod cg;
pub mod cm;
pub mod cv;
pub mod thread;
pub mod vt;

pub use cf::{CfDict, CfOwned, OSStatus};
pub use cv::{PixelBuffer, WritablePixelBuffer};

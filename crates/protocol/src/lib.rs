//! OpenSky wire protocol.
//!
//! Three kinds of traffic share one QUIC connection:
//!
//! * **Video** — unreliable datagrams. Each encoded frame is split into fragments
//!   ([`wire::FragHeader`]); the receiver reassembles and never waits for a
//!   retransmission ([`reassembly::Reassembler`]).
//! * **Audio** — unreliable datagrams, one Opus packet each ([`wire::AudioHeader`]).
//! * **Control / input** — reliable streams carrying length-prefixed
//!   [`postcard`] messages ([`msg`], [`input`]).
//!
//! This crate is pure data + logic: no sockets, no platform APIs (apart from the
//! monotonic clock), so it is shared verbatim by host and client.

pub mod clock;
pub mod input;
pub mod keymap;
pub mod msg;
pub mod nal;
pub mod reassembly;
pub mod wire;

/// Bumped on any incompatible wire change. Host and client must match exactly.
pub const PROTOCOL_VERSION: u16 = 1;
/// TLS ALPN identifier.
pub const ALPN: &[u8] = b"opensky/1";
/// Default UDP port the host listens on.
pub const DEFAULT_PORT: u16 = 47800;

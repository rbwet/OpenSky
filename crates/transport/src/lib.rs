//! QUIC transport for OpenSky.
//!
//! One connection carries everything:
//!
//! * video and audio as **unreliable datagrams** (never retransmitted, never
//!   head-of-line blocked),
//! * control and input as **reliable streams**.
//!
//! Security model: TLS 1.3 with a self-signed host certificate that the client
//! **pins by SHA-256 fingerprint** (there is no CA and no central server), plus
//! a shared pairing token the client presents inside the encrypted channel.

mod framing;
mod identity;
#[cfg(unix)]
mod secret;
mod tls;
mod video;

pub use framing::{read_msg, write_msg, FramingError};
pub use identity::{parse_fingerprint, Fingerprint, Identity};
#[cfg(unix)]
pub use secret::PrivateDir;
pub use tls::{client_config, server_config, transport_config, CongestionControl, PinnedServer, Tuning};
pub use video::{SendError, SendMonitor, SentFrame, VideoSender};

use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;

pub use quinn;

/// Binds the host's listening endpoint.
pub fn server_endpoint(bind: SocketAddr, identity: &Identity, tuning: &Tuning) -> Result<quinn::Endpoint> {
    let config = server_config(identity, tuning)?;
    quinn::Endpoint::server(config, bind).with_context(|| format!("binding UDP {bind}"))
}

/// Connects to a host, verifying its certificate against `pin`.
///
/// Returns the connection and the fingerprint the host actually presented (so a
/// trust-on-first-use caller can remember it).
pub async fn connect(
    addr: SocketAddr,
    pin: Option<Fingerprint>,
    tuning: &Tuning,
) -> Result<(quinn::Endpoint, quinn::Connection, Fingerprint)> {
    let bind: SocketAddr = if addr.is_ipv4() { "0.0.0.0:0".parse()? } else { "[::]:0".parse()? };
    let mut endpoint = quinn::Endpoint::client(bind).context("binding client UDP socket")?;
    let pinned = Arc::new(PinnedServer::new(pin));
    endpoint.set_default_client_config(client_config(pinned.clone(), tuning)?);
    // The server name is not used for verification (the pin is), but TLS wants one.
    let conn = endpoint
        .connect(addr, "opensky")
        .context("starting QUIC handshake")?
        .await
        .map_err(|e| match pinned.mismatch() {
            Some((expected, got)) => anyhow::anyhow!(
                "host certificate does not match the pinned fingerprint\n  expected {}\n  received {}\n\
                 If the host's identity was deliberately regenerated, remove the old pin and pair again.",
                expected.to_hex(),
                got.to_hex()
            ),
            None => anyhow::Error::new(e).context(format!("connecting to {addr}")),
        })?;
    let seen = pinned.seen().context("handshake finished without a server certificate")?;
    Ok((endpoint, conn, seen))
}

/// Connects just far enough to learn which certificate a host presents, then
/// disconnects. Nothing application-level is sent.
///
/// This is the first half of trust-on-first-use: show the fingerprint to the
/// user, and only after they approve it [`connect`] again with it pinned. Doing
/// it in two connections means no unauthenticated connection is held open
/// while a human reads a fingerprint (the host gives such connections only a
/// few seconds), and the pairing token only ever travels on a pinned connection.
pub async fn probe_fingerprint(addr: SocketAddr, tuning: &Tuning) -> Result<Fingerprint> {
    let (endpoint, conn, seen) = connect(addr, None, tuning).await?;
    conn.close(0u32.into(), b"fingerprint probe");
    // Let the close reach the host so it does not sit waiting for a Hello.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), endpoint.wait_idle()).await;
    Ok(seen)
}

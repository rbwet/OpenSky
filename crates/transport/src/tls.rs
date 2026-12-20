//! TLS + QUIC configuration.

use crate::identity::{Fingerprint, Identity};
use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionControl {
    /// Model-based; does not collapse its window on stray (Wi-Fi) packet loss.
    Bbr,
    /// Loss-based; quinn's conservative default.
    Cubic,
}

/// Transport knobs shared by host and client.
#[derive(Debug, Clone)]
pub struct Tuning {
    pub congestion: CongestionControl,
    /// Bytes of outgoing datagrams quinn may queue before it starts discarding
    /// the oldest. This is a *capacity*, sized to hold one worst-case keyframe;
    /// it is not how much we let queue up. The sender refuses a frame that
    /// would not fit ([`crate::VideoSender::send`]) and the host stops encoding
    /// as soon as more than a frame or two is waiting.
    pub datagram_send_buffer: usize,
    /// Bytes of incoming datagrams buffered until the application reads them.
    /// The receiver drains this continuously; the bound only matters if it
    /// stalls, in which case old datagrams are discarded rather than replayed.
    pub datagram_recv_buffer: usize,
    pub idle_timeout: Duration,
    pub keep_alive: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            congestion: CongestionControl::Bbr,
            datagram_send_buffer: 1024 * 1024,
            datagram_recv_buffer: 1024 * 1024,
            idle_timeout: Duration::from_secs(8),
            keep_alive: Duration::from_secs(1),
        }
    }
}

/// Flow-control window for each reliable stream, in bytes: a few hundred input
/// events, or dozens of typical control messages. (This is a window, not a
/// message size limit: a larger message simply crosses in several windows.)
const STREAM_WINDOW: u32 = 8 * 1024;

pub fn transport_config(tuning: &Tuning) -> Result<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.datagram_send_buffer_size(tuning.datagram_send_buffer);
    t.datagram_receive_buffer_size(Some(tuning.datagram_recv_buffer));
    t.max_idle_timeout(Some(tuning.idle_timeout.try_into().context("idle timeout out of range")?));
    t.keep_alive_interval(Some(tuning.keep_alive));
    // Assume a LAN-ish path until measured; a pessimistic initial RTT delays
    // loss detection and pacing on exactly the links where we want to be fastest.
    t.initial_rtt(Duration::from_millis(20));
    // Only a handful of streams are ever open (control, input).
    t.max_concurrent_bidi_streams(8u32.into());
    t.max_concurrent_uni_streams(8u32.into());
    // Streams here carry control messages and input events: tiny, and only
    // useful fresh. The defaults (megabytes of window) would let seconds of
    // stale input sit "successfully written" inside QUIC during a network
    // stall, out of reach of the client's coalescing queue, and replay when
    // the link returns. Small windows push that backpressure up to the
    // application quickly. (Datagrams — video and audio — are unaffected.)
    t.stream_receive_window(STREAM_WINDOW.into());
    t.receive_window((STREAM_WINDOW * 4).into());
    t.send_window(STREAM_WINDOW as u64 * 4);
    match tuning.congestion {
        CongestionControl::Bbr => {
            t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
        }
        CongestionControl::Cubic => {
            t.congestion_controller_factory(Arc::new(quinn::congestion::CubicConfig::default()));
        }
    }
    Ok(t)
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    // ring keeps the build pure-Rust-plus-asm (no cmake / C toolchain beyond cc).
    // rustls flags it as deprecated only because it lacks post-quantum key
    // exchange; switching to aws-lc-rs is a drop-in change here if that matters.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn server_config(identity: &Identity, tuning: &Tuning) -> Result<quinn::ServerConfig> {
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configuring TLS 1.3")?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .context("loading host certificate")?;
    tls.alpn_protocols = vec![opensky_protocol::ALPN.to_vec()];
    // No 0-RTT: early data is replayable, and the first message is an auth token.
    tls.max_early_data_size = 0;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport_config(tuning)?));
    Ok(config)
}

pub fn client_config(pinned: Arc<PinnedServer>, tuning: &Tuning) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("configuring TLS 1.3")?
        .dangerous()
        .with_custom_certificate_verifier(pinned)
        .with_no_client_auth();
    tls.alpn_protocols = vec![opensky_protocol::ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport_config(tuning)?));
    Ok(config)
}

/// Certificate verifier that accepts exactly one certificate: the one whose
/// SHA-256 fingerprint was pinned. With no pin it accepts any certificate and
/// records its fingerprint (trust on first use) — the caller decides what to do
/// with that.
///
/// The TLS handshake signature is still verified, so the peer must hold the
/// private key of the pinned certificate; a copied certificate is not enough.
#[derive(Debug)]
pub struct PinnedServer {
    expected: Option<Fingerprint>,
    seen: Mutex<Option<Fingerprint>>,
    provider: Arc<CryptoProvider>,
}

impl PinnedServer {
    pub fn new(expected: Option<Fingerprint>) -> Self {
        Self { expected, seen: Mutex::new(None), provider: provider() }
    }

    /// Fingerprint of the certificate the server presented, if any.
    pub fn seen(&self) -> Option<Fingerprint> {
        *self.seen.lock().unwrap()
    }

    /// `(expected, received)` if the server presented the wrong certificate.
    pub fn mismatch(&self) -> Option<(Fingerprint, Fingerprint)> {
        match (self.expected, self.seen()) {
            (Some(e), Some(s)) if e != s => Some((e, s)),
            _ => None,
        }
    }
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = Fingerprint::of(end_entity.as_ref());
        *self.seen.lock().unwrap() = Some(got);
        match self.expected {
            Some(expected) if expected != got => {
                Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

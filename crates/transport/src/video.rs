//! Sends encoded frames as fragmented datagrams.

use bytes::Bytes;
use opensky_protocol::wire::{fragment_frame, write_frame_prefix, FragHeader, FrameMeta, MAX_FRAME_BYTES};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("connection lost")]
    ConnectionLost,
    #[error("peer does not accept datagrams")]
    DatagramsUnsupported,
    #[error("frame of {0} bytes cannot be fragmented")]
    Unfragmentable(usize),
    /// Queuing this frame would force QUIC to discard datagrams that are still
    /// waiting to be sent (possibly this frame's own first fragments). Nothing
    /// was sent.
    #[error("send queue cannot hold a {needed} byte frame ({available} bytes free)")]
    WouldOverflow { needed: usize, available: usize },
}

#[derive(Debug, Clone, Copy)]
pub struct SentFrame {
    pub frame_id: u32,
    pub datagrams: usize,
    pub bytes: usize,
}

/// quinn charges each queued datagram its payload plus a small fixed cost.
/// This is a deliberate over-estimate of that cost for admission control.
const PER_DATAGRAM_COST: usize = 64;

/// Fragments frames and hands them to QUIC. Callable from any thread — in
/// practice the encoder's output callback, so a frame goes from the hardware
/// encoder to the socket queue without an intermediate hop.
pub struct VideoSender {
    conn: quinn::Connection,
    next_frame_id: AtomicU32,
    /// `datagram_send_buffer_space()` with nothing queued. quinn reports
    /// slightly less than the configured buffer even when empty, so backlog
    /// is measured against this baseline rather than the configured size.
    empty_space: usize,
}

impl VideoSender {
    /// Must be created before any datagram is sent on `conn`, so that the
    /// empty-queue baseline is accurate.
    pub fn new(conn: quinn::Connection) -> Self {
        let empty_space = conn.datagram_send_buffer_space();
        Self { conn, next_frame_id: AtomicU32::new(0), empty_space }
    }

    /// Id of the most recently sent frame.
    pub fn last_frame_id(&self) -> Option<u32> {
        match self.next_frame_id.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n - 1),
        }
    }

    /// Bytes of datagrams queued in QUIC but not yet on the wire; zero when the
    /// queue is empty. A backlog of more than a frame or so means the path is
    /// congested and the caller should hold off encoding.
    pub fn backlog(&self) -> usize {
        self.empty_space.saturating_sub(self.conn.datagram_send_buffer_space())
    }

    /// Total queue capacity, for sizing backlog thresholds.
    pub fn capacity(&self) -> usize {
        self.empty_space
    }

    fn unavailable(&self) -> SendError {
        match self.conn.close_reason() {
            Some(_) => SendError::ConnectionLost,
            None => SendError::DatagramsUnsupported,
        }
    }

    /// Sends one frame, or nothing at all. Never blocks.
    ///
    /// On any error no fragment of the frame was queued **and no frame id was
    /// consumed**; the caller must treat the frame as lost (the next frame it
    /// sends has to be a keyframe).
    pub fn send(&self, meta: &FrameMeta, keyframe: bool, param_sets: &[&[u8]], data: &[u8]) -> Result<SentFrame, SendError> {
        let max = self.conn.max_datagram_size().ok_or_else(|| self.unavailable())?;
        let mut prefix = Vec::with_capacity(FrameMeta::LEN + param_sets.iter().map(|p| p.len() + 2).sum::<usize>());
        write_frame_prefix(meta, param_sets, &mut prefix);

        // Whole-frame admission: quinn drops the *oldest* queued datagrams when
        // its buffer fills, so a frame that does not fit would silently evict
        // earlier fragments (even its own) while every send call "succeeds".
        let total = prefix.len() + data.len();
        if total > MAX_FRAME_BYTES || max <= FragHeader::LEN {
            return Err(SendError::Unfragmentable(total));
        }
        let fragments = total.div_ceil(max - FragHeader::LEN);
        let needed = total + fragments * (FragHeader::LEN + PER_DATAGRAM_COST);
        let available = self.conn.datagram_send_buffer_space();
        if needed > available {
            return Err(SendError::WouldOverflow { needed, available });
        }

        let frame_id = self.next_frame_id.load(Ordering::Relaxed);
        let mut bytes = 0usize;
        let mut failed = false;
        let count = fragment_frame(frame_id, keyframe, &[&prefix, data], max, |dgram| {
            bytes += dgram.len();
            if !failed && self.conn.send_datagram(Bytes::from(dgram)).is_err() {
                failed = true;
            }
        })
        .ok_or(SendError::Unfragmentable(total))?;
        // The id is spent once any fragment may have gone out, so a receiver
        // can never see two different frames under one id.
        self.next_frame_id.store(frame_id.wrapping_add(1), Ordering::Relaxed);
        if failed {
            return Err(self.unavailable());
        }
        Ok(SentFrame { frame_id, datagrams: count, bytes })
    }
}

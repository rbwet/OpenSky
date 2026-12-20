//! Sends encoded frames as fragmented datagrams.

use bytes::Bytes;
use opensky_protocol::wire::{fragment_frame, write_frame_prefix, FrameMeta};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("connection lost")]
    ConnectionLost,
    #[error("peer does not accept datagrams")]
    DatagramsUnsupported,
    #[error("frame of {0} bytes cannot be fragmented")]
    Unfragmentable(usize),
}

#[derive(Debug, Clone, Copy)]
pub struct SentFrame {
    pub frame_id: u32,
    pub datagrams: usize,
    pub bytes: usize,
}

/// Fragments frames and hands them to QUIC. Callable from any thread — in
/// practice the encoder's output callback, so a frame goes from the hardware
/// encoder to the socket queue without an intermediate hop.
pub struct VideoSender {
    conn: quinn::Connection,
    next_frame_id: AtomicU32,
    send_buffer: usize,
}

impl VideoSender {
    /// `send_buffer` must be the `datagram_send_buffer` the connection was
    /// configured with (used to compute [`VideoSender::backlog`]).
    pub fn new(conn: quinn::Connection, send_buffer: usize) -> Self {
        Self { conn, next_frame_id: AtomicU32::new(0), send_buffer }
    }

    /// Id of the most recently sent frame.
    pub fn last_frame_id(&self) -> Option<u32> {
        match self.next_frame_id.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n - 1),
        }
    }

    /// Bytes of datagrams queued in QUIC but not yet on the wire. Non-zero
    /// backlog means the path is congested: the caller should skip capturing
    /// rather than add to the queue.
    pub fn backlog(&self) -> usize {
        self.send_buffer.saturating_sub(self.conn.datagram_send_buffer_space())
    }

    /// Sends one frame. Never blocks: if QUIC's datagram buffer is full the
    /// oldest queued datagrams are discarded (and the receiver will ask for a
    /// keyframe), which is the correct trade for latency.
    pub fn send(&self, meta: &FrameMeta, keyframe: bool, param_sets: &[&[u8]], data: &[u8]) -> Result<SentFrame, SendError> {
        let max = self.conn.max_datagram_size().ok_or_else(|| match self.conn.close_reason() {
            Some(_) => SendError::ConnectionLost,
            None => SendError::DatagramsUnsupported,
        })?;
        let mut prefix = Vec::with_capacity(FrameMeta::LEN + param_sets.iter().map(|p| p.len() + 2).sum::<usize>());
        write_frame_prefix(meta, param_sets, &mut prefix);

        let frame_id = self.next_frame_id.fetch_add(1, Ordering::Relaxed);
        let mut bytes = 0usize;
        let mut failed = false;
        let count = fragment_frame(frame_id, keyframe, &[&prefix, data], max, |dgram| {
            bytes += dgram.len();
            if !failed && self.conn.send_datagram(Bytes::from(dgram)).is_err() {
                failed = true;
            }
        })
        .ok_or(SendError::Unfragmentable(prefix.len() + data.len()))?;
        if failed {
            return Err(match self.conn.close_reason() {
                Some(_) => SendError::ConnectionLost,
                None => SendError::DatagramsUnsupported,
            });
        }
        Ok(SentFrame { frame_id, datagrams: count, bytes })
    }
}

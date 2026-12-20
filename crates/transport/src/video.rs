//! Sends encoded frames as fragmented datagrams.

use bytes::Bytes;
use opensky_protocol::wire::{fragment_frame, write_frame_prefix, FragHeader, FrameMeta, MAX_FRAME_BYTES};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// Refused before anything was queued; no frame id was consumed. The frame
    /// would fit once the current backlog has drained.
    #[error("send queue is too full for a {needed} byte frame ({available} bytes free)")]
    WouldOverflow { needed: usize, available: usize },
    /// Refused before anything was queued; no frame id was consumed. The frame
    /// cannot fit even in an empty queue, so retrying is pointless: the encoder
    /// has to produce something smaller (lower bitrate or resolution).
    #[error("a {needed} byte frame exceeds the send queue's total capacity of {capacity} bytes")]
    ExceedsCapacity { needed: usize, capacity: usize },
    /// Refused before anything was queued; no frame id was consumed.
    #[error("frame of {0} bytes cannot be fragmented")]
    Unfragmentable(usize),
    /// Refused before anything was queued; no frame id was consumed.
    #[error("the connection cannot carry datagrams (closed, or the peer does not accept them)")]
    Unavailable,
    /// The connection failed partway through: some fragments of this frame may
    /// have been queued. Its frame id is spent and will not be reused.
    #[error("connection lost while sending frame {frame_id}")]
    Interrupted { frame_id: u32 },
}

impl SendError {
    /// True if no fragment of the frame was queued and no frame id was used.
    pub fn nothing_sent(&self) -> bool {
        !matches!(self, SendError::Interrupted { .. })
    }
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

const NO_FRAME: u64 = u64::MAX;

struct Shared {
    conn: quinn::Connection,
    /// `datagram_send_buffer_space()` with nothing queued. quinn reports
    /// slightly less than the configured buffer even when empty, so backlog
    /// is measured against this baseline rather than the configured size.
    empty_space: usize,
    /// Id of the last frame handed to QUIC, or `NO_FRAME`.
    last_frame_id: AtomicU64,
}

/// The single producer of video datagrams on a connection.
///
/// `send` takes `&mut self` and the type is not `Clone`, so admission check, id
/// allocation and enqueue form one uninterruptible transaction by construction:
/// two frames can never race for the same id or the same queue space. Other
/// threads observe the sender through a [`SendMonitor`].
///
/// It must also be the *only* source of datagrams on its connection (true for
/// the host: audio flows the other way), or the admission check is meaningless.
pub struct VideoSender {
    shared: Arc<Shared>,
    next_frame_id: AtomicU32,
}

/// A read-only, cloneable view of a [`VideoSender`]'s queue.
#[derive(Clone)]
pub struct SendMonitor {
    shared: Arc<Shared>,
}

impl SendMonitor {
    /// Bytes of datagrams queued in QUIC but not yet on the wire; zero when the
    /// queue is empty. A backlog of more than a frame or so means the path is
    /// congested and the caller should hold off encoding.
    pub fn backlog(&self) -> usize {
        self.shared.empty_space.saturating_sub(self.shared.conn.datagram_send_buffer_space())
    }

    /// Total queue capacity: the largest frame (after fragmentation overhead)
    /// that could ever be sent.
    pub fn capacity(&self) -> usize {
        self.shared.empty_space
    }

    /// Id of the most recently sent frame.
    pub fn last_frame_id(&self) -> Option<u32> {
        match self.shared.last_frame_id.load(Ordering::Relaxed) {
            NO_FRAME => None,
            id => Some(id as u32),
        }
    }
}

impl VideoSender {
    /// Must be created before any datagram is sent on `conn`, so that the
    /// empty-queue baseline is accurate.
    pub fn new(conn: quinn::Connection) -> (Self, SendMonitor) {
        let empty_space = conn.datagram_send_buffer_space();
        let shared = Arc::new(Shared { conn, empty_space, last_frame_id: AtomicU64::new(NO_FRAME) });
        (Self { shared: shared.clone(), next_frame_id: AtomicU32::new(0) }, SendMonitor { shared })
    }

    /// Sends one frame. Never blocks.
    ///
    /// Either the whole frame is queued, or the error says what happened:
    /// every variant except [`SendError::Interrupted`] guarantees nothing was
    /// queued and no id was consumed. In all error cases the frame is lost to
    /// the receiver, so the next frame sent must be a keyframe.
    pub fn send(&mut self, meta: &FrameMeta, keyframe: bool, param_sets: &[&[u8]], data: &[u8]) -> Result<SentFrame, SendError> {
        let conn = &self.shared.conn;
        let max = conn.max_datagram_size().ok_or(SendError::Unavailable)?;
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
        if needed > self.shared.empty_space {
            return Err(SendError::ExceedsCapacity { needed, capacity: self.shared.empty_space });
        }
        let available = conn.datagram_send_buffer_space();
        if needed > available {
            return Err(SendError::WouldOverflow { needed, available });
        }

        // `&mut self`: nothing else can allocate an id or enqueue between the
        // admission check above and the last fragment below.
        let frame_id = *self.next_frame_id.get_mut();
        let mut bytes = 0usize;
        let mut sent = 0usize;
        let mut failed = false;
        let count = fragment_frame(frame_id, keyframe, &[&prefix, data], max, |dgram| {
            let len = dgram.len();
            match conn.send_datagram(Bytes::from(dgram)) {
                Ok(()) => {
                    bytes += len;
                    sent += 1;
                    ControlFlow::Continue(())
                }
                Err(_) => {
                    // The connection is gone: do not build the remaining fragments.
                    failed = true;
                    ControlFlow::Break(())
                }
            }
        })
        .ok_or(SendError::Unfragmentable(total))?;

        if failed && sent == 0 {
            // The very first fragment was refused: nothing went out.
            return Err(SendError::Unavailable);
        }
        // The id is spent as soon as one fragment may have gone out, so a
        // receiver can never see two different frames under one id.
        *self.next_frame_id.get_mut() = frame_id.wrapping_add(1);
        self.shared.last_frame_id.store(frame_id as u64, Ordering::Relaxed);
        if failed {
            return Err(SendError::Interrupted { frame_id });
        }
        Ok(SentFrame { frame_id, datagrams: count, bytes })
    }
}

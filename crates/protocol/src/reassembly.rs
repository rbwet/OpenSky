//! Reassembles video fragments into frames, without ever waiting.
//!
//! Video is a chain of P-frames hanging off the last keyframe, so a frame is only
//! useful if every frame since that keyframe was delivered. The policy is
//! therefore strict and latency-first:
//!
//! * A complete frame is delivered immediately if it is a keyframe, or if it is
//!   exactly `last_delivered + 1`.
//! * Anything else means the chain is broken: the frame is dropped and the
//!   caller is told to request a keyframe. Nothing is ever buffered "in case"
//!   the missing packets show up.
//! * A partially received frame that stalls for longer than a deadline is
//!   declared lost, so a tail drop followed by a static screen still recovers.

use crate::wire::{FragHeader, WireError};

/// How many frames may be partially assembled at once. Fragments of consecutive
/// frames interleave only under reordering, so this stays tiny.
const MAX_IN_FLIGHT: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// A decodable frame. `payload` is the reassembled frame (see [`crate::wire::parse_frame`]).
    Frame { frame_id: u32, keyframe: bool, payload: Vec<u8> },
    /// The reference chain broke; the caller should ask the host for a keyframe.
    /// Reported once per break (and again by [`Reassembler::poll`] on stalls).
    NeedKeyframe,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub frames_delivered: u64,
    /// Frames abandoned incomplete or skipped because the chain was broken.
    pub frames_lost: u64,
    pub fragments_received: u64,
    pub fragments_invalid: u64,
    pub fragments_stale: u64,
}

struct Partial {
    frame_id: u32,
    keyframe: bool,
    frag_count: u16,
    frag_size: u16,
    received: u16,
    have: Vec<bool>,
    buf: Vec<u8>,
    last_len: Option<usize>,
    first_seen_us: u64,
}

impl Partial {
    fn new(h: &FragHeader, now_us: u64) -> Self {
        Self {
            frame_id: h.frame_id,
            keyframe: h.is_keyframe(),
            frag_count: h.frag_count,
            frag_size: h.frag_size,
            received: 0,
            have: vec![false; h.frag_count as usize],
            buf: vec![0u8; h.frag_count as usize * h.frag_size as usize],
            last_len: None,
            first_seen_us: now_us,
        }
    }

    /// Returns true once every fragment has arrived.
    fn add(&mut self, h: &FragHeader, payload: &[u8]) -> bool {
        let idx = h.frag_index as usize;
        if self.have[idx] {
            return false;
        }
        let off = idx * self.frag_size as usize;
        self.buf[off..off + payload.len()].copy_from_slice(payload);
        self.have[idx] = true;
        self.received += 1;
        if h.frag_index + 1 == self.frag_count {
            self.last_len = Some(payload.len());
        }
        self.received == self.frag_count
    }

    fn finish(mut self) -> Vec<u8> {
        let last = self.last_len.unwrap_or(self.frag_size as usize);
        self.buf.truncate((self.frag_count as usize - 1) * self.frag_size as usize + last);
        self.buf
    }
}

/// `a` is strictly newer than `b`, with wrap-around.
#[inline]
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

pub struct Reassembler {
    partials: Vec<Partial>,
    last_delivered: Option<u32>,
    /// Newest frame id seen in any fragment.
    newest_seen: Option<u32>,
    need_keyframe: bool,
    /// How long an incomplete frame may stall before it is declared lost.
    stall_deadline_us: u64,
    stats: Stats,
}

impl Reassembler {
    /// `stall_deadline_us`: how long to tolerate an incomplete frame. A frame's
    /// fragments are sent back to back, so tens of milliseconds is generous.
    pub fn new(stall_deadline_us: u64) -> Self {
        Self {
            partials: Vec::with_capacity(MAX_IN_FLIGHT),
            last_delivered: None,
            newest_seen: None,
            need_keyframe: false,
            stall_deadline_us,
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn last_delivered(&self) -> Option<u32> {
        self.last_delivered
    }

    /// True while frames are being discarded pending a keyframe.
    pub fn waiting_for_keyframe(&self) -> bool {
        self.need_keyframe
    }

    /// Feeds one video datagram. `now_us` is any monotonic clock.
    pub fn push(&mut self, dgram: &[u8], now_us: u64) -> Result<Option<Output>, WireError> {
        let (h, payload) = match FragHeader::parse(dgram) {
            Ok(v) => v,
            Err(e) => {
                self.stats.fragments_invalid += 1;
                return Err(e);
            }
        };
        self.stats.fragments_received += 1;

        if let Some(last) = self.last_delivered {
            if !newer(h.frame_id, last) {
                self.stats.fragments_stale += 1;
                return Ok(None);
            }
        }
        if self.newest_seen.is_none_or(|n| newer(h.frame_id, n)) {
            self.newest_seen = Some(h.frame_id);
        }

        let idx = match self.partials.iter().position(|p| p.frame_id == h.frame_id) {
            Some(i) => {
                let p = &self.partials[i];
                if p.frag_count != h.frag_count || p.frag_size != h.frag_size {
                    self.stats.fragments_invalid += 1;
                    return Err(WireError::Invalid("fragment disagrees with its frame"));
                }
                i
            }
            None => {
                let mut broke = false;
                if self.partials.len() == MAX_IN_FLIGHT {
                    // Evict the oldest in-flight frame; it is not going to complete in time.
                    let oldest = (0..self.partials.len())
                        .min_by_key(|&i| self.partials[i].frame_id.wrapping_sub(h.frame_id) as i32)
                        .unwrap();
                    if !newer(h.frame_id, self.partials[oldest].frame_id) {
                        // The incoming fragment is itself the oldest: ignore it.
                        self.stats.fragments_stale += 1;
                        return Ok(None);
                    }
                    let evicted = self.partials.swap_remove(oldest);
                    if self.last_delivered.is_none_or(|last| newer(evicted.frame_id, last)) {
                        // Its stragglers are now stale rather than a fresh partial.
                        self.last_delivered = Some(evicted.frame_id);
                    }
                    self.stats.frames_lost += 1;
                    broke = true;
                }
                self.partials.push(Partial::new(&h, now_us));
                if broke && !self.need_keyframe {
                    // Fall through to add the fragment, but report the break first
                    // if this fragment does not itself complete a frame.
                    let i = self.partials.len() - 1;
                    if !self.partials[i].add(&h, payload) {
                        self.need_keyframe = true;
                        return Ok(Some(Output::NeedKeyframe));
                    }
                    return Ok(self.complete(i));
                }
                self.partials.len() - 1
            }
        };

        if !self.partials[idx].add(&h, payload) {
            return Ok(None);
        }
        Ok(self.complete(idx))
    }

    fn complete(&mut self, idx: usize) -> Option<Output> {
        let done = self.partials.swap_remove(idx);
        let frame_id = done.frame_id;
        let keyframe = done.keyframe;

        // Older in-flight frames can no longer be delivered in order.
        let before = self.partials.len();
        self.partials.retain(|p| newer(p.frame_id, frame_id));
        self.stats.frames_lost += (before - self.partials.len()) as u64;

        let in_order = match self.last_delivered {
            Some(last) => frame_id == last.wrapping_add(1),
            None => false,
        };
        if keyframe || (in_order && !self.need_keyframe) {
            self.need_keyframe = false;
            self.last_delivered = Some(frame_id);
            self.stats.frames_delivered += 1;
            return Some(Output::Frame { frame_id, keyframe, payload: done.finish() });
        }

        // Chain is broken: this P-frame references something we never decoded.
        // Advance past it so its late duplicates are ignored.
        self.last_delivered = Some(frame_id);
        self.stats.frames_lost += 1;
        if self.need_keyframe {
            None
        } else {
            self.need_keyframe = true;
            Some(Output::NeedKeyframe)
        }
    }

    /// Call periodically (every few milliseconds). Declares stalled partial
    /// frames lost and reports whether a keyframe is needed because of it.
    pub fn poll(&mut self, now_us: u64) -> Option<Output> {
        let deadline = self.stall_deadline_us;
        let before = self.partials.len();
        let mut newest_dropped: Option<u32> = None;
        self.partials.retain(|p| {
            let stalled = now_us.saturating_sub(p.first_seen_us) > deadline;
            if stalled && newest_dropped.is_none_or(|n| newer(p.frame_id, n)) {
                newest_dropped = Some(p.frame_id);
            }
            !stalled
        });
        let dropped = before - self.partials.len();
        if dropped == 0 {
            return None;
        }
        self.stats.frames_lost += dropped as u64;
        if let Some(id) = newest_dropped {
            if self.last_delivered.is_none_or(|last| newer(id, last)) {
                self.last_delivered = Some(id);
            }
        }
        if self.need_keyframe {
            None
        } else {
            self.need_keyframe = true;
            Some(Output::NeedKeyframe)
        }
    }

    /// The host says `host_last` is the newest frame it has sent. If we never saw
    /// any fragment of it (a whole frame vanished and the screen then went
    /// static), the chain is broken even though nothing looks wrong locally.
    pub fn note_host_progress(&mut self, host_last: u32) -> Option<Output> {
        let missing = match self.newest_seen {
            Some(seen) => newer(host_last, seen),
            None => true,
        };
        if !missing {
            return None;
        }
        self.newest_seen = Some(host_last);
        if self.last_delivered.is_none_or(|last| newer(host_last, last)) {
            self.last_delivered = Some(host_last);
        }
        self.stats.frames_lost += 1;
        if self.need_keyframe {
            None
        } else {
            self.need_keyframe = true;
            Some(Output::NeedKeyframe)
        }
    }

    /// Marks the chain broken from the outside (e.g. the decoder rejected a
    /// frame). Returns true if this is a new break, i.e. a keyframe should be
    /// requested now.
    pub fn force_keyframe(&mut self) -> bool {
        let was = self.need_keyframe;
        self.need_keyframe = true;
        !was
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::fragment_frame;

    fn frags(id: u32, key: bool, len: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
        let body: Vec<u8> = (0..len).map(|i| (i as u32).wrapping_mul(31).wrapping_add(id) as u8).collect();
        let mut out = Vec::new();
        fragment_frame(id, key, &[&body], FragHeader::LEN + 100, |d| out.push(d)).unwrap();
        (out, body)
    }

    fn feed(r: &mut Reassembler, dgrams: &[Vec<u8>]) -> Vec<Output> {
        dgrams.iter().filter_map(|d| r.push(d, 0).unwrap()).collect()
    }

    #[test]
    fn in_order_delivery() {
        let mut r = Reassembler::new(50_000);
        let (k, kb) = frags(0, true, 950);
        let (p, pb) = frags(1, false, 40);
        assert_eq!(feed(&mut r, &k), vec![Output::Frame { frame_id: 0, keyframe: true, payload: kb }]);
        assert_eq!(feed(&mut r, &p), vec![Output::Frame { frame_id: 1, keyframe: false, payload: pb }]);
        assert_eq!(r.stats().frames_delivered, 2);
        assert_eq!(r.stats().frames_lost, 0);
    }

    #[test]
    fn reordered_fragments_within_a_frame() {
        let mut r = Reassembler::new(50_000);
        let (mut k, kb) = frags(5, true, 777);
        k.reverse();
        assert_eq!(feed(&mut r, &k), vec![Output::Frame { frame_id: 5, keyframe: true, payload: kb }]);
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut r = Reassembler::new(50_000);
        let (k, kb) = frags(0, true, 350);
        let mut twice = k.clone();
        twice.insert(1, k[0].clone());
        assert_eq!(feed(&mut r, &twice), vec![Output::Frame { frame_id: 0, keyframe: true, payload: kb }]);
        // Late duplicates of a delivered frame are stale.
        assert_eq!(feed(&mut r, &k), vec![]);
        assert_eq!(r.stats().fragments_stale, k.len() as u64);
    }

    #[test]
    fn first_frame_must_be_a_keyframe() {
        let mut r = Reassembler::new(50_000);
        let (p, _) = frags(10, false, 50);
        assert_eq!(feed(&mut r, &p), vec![Output::NeedKeyframe]);
        let (p2, _) = frags(11, false, 50);
        assert_eq!(feed(&mut r, &p2), vec![], "only one request per break");
        let (k, kb) = frags(12, true, 50);
        assert_eq!(feed(&mut r, &k), vec![Output::Frame { frame_id: 12, keyframe: true, payload: kb }]);
        assert!(!r.waiting_for_keyframe());
    }

    #[test]
    fn lost_frame_breaks_chain_until_keyframe() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        // Frame 1 loses a fragment; frame 2 arrives whole.
        let (p1, _) = frags(1, false, 300);
        assert_eq!(feed(&mut r, &p1[..p1.len() - 1]), vec![]);
        let (p2, _) = frags(2, false, 300);
        assert_eq!(feed(&mut r, &p2), vec![Output::NeedKeyframe]);
        // Frame 1's missing piece shows up late: must not be delivered.
        assert_eq!(feed(&mut r, &p1[p1.len() - 1..]), vec![]);
        let (p3, _) = frags(3, false, 300);
        assert_eq!(feed(&mut r, &p3), vec![]);
        let (k4, kb) = frags(4, true, 300);
        assert_eq!(feed(&mut r, &k4), vec![Output::Frame { frame_id: 4, keyframe: true, payload: kb }]);
        let (p5, pb) = frags(5, false, 300);
        assert_eq!(feed(&mut r, &p5), vec![Output::Frame { frame_id: 5, keyframe: false, payload: pb }]);
        assert_eq!(r.stats().frames_delivered, 3);
        assert_eq!(r.stats().frames_lost, 3); // 1 (incomplete), 2 and 3 (broken chain)
    }

    #[test]
    fn stalled_partial_frame_times_out() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        let (p1, _) = frags(1, false, 300);
        r.push(&p1[0], 1_000).unwrap();
        assert_eq!(r.poll(40_000), None, "not stalled yet");
        assert_eq!(r.poll(60_000), Some(Output::NeedKeyframe));
        assert_eq!(r.poll(70_000), None, "reported once");
        // The rest of frame 1 arriving now is stale.
        assert_eq!(feed(&mut r, &p1[1..]), vec![]);
        assert!(r.waiting_for_keyframe());
    }

    #[test]
    fn host_progress_reveals_a_vanished_frame() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        assert_eq!(r.note_host_progress(0), None);
        // Frame 1 was sent but every fragment was lost.
        assert_eq!(r.note_host_progress(1), Some(Output::NeedKeyframe));
        assert_eq!(r.note_host_progress(1), None);
        let (k2, kb) = frags(2, true, 300);
        assert_eq!(feed(&mut r, &k2), vec![Output::Frame { frame_id: 2, keyframe: true, payload: kb }]);
    }

    #[test]
    fn frame_ids_wrap() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(u32::MAX, true, 120);
        assert_eq!(feed(&mut r, &k).len(), 1);
        let (p, pb) = frags(0, false, 120);
        assert_eq!(feed(&mut r, &p), vec![Output::Frame { frame_id: 0, keyframe: false, payload: pb }]);
    }

    #[test]
    fn too_many_in_flight_frames_evicts_oldest() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        // Five frames each missing their last fragment.
        let mut outputs = Vec::new();
        for id in 1..=5u32 {
            let (p, _) = frags(id, false, 300);
            outputs.extend(feed(&mut r, &p[..p.len() - 1]));
        }
        assert_eq!(outputs, vec![Output::NeedKeyframe]);
        assert!(r.waiting_for_keyframe());
    }

    #[test]
    fn inconsistent_fragment_is_rejected() {
        let mut r = Reassembler::new(50_000);
        let (k, _) = frags(0, true, 300);
        r.push(&k[0], 0).unwrap();
        let mut bad = k[1].clone();
        // Claim a different fragment count for the same frame.
        bad[8..10].copy_from_slice(&9u16.to_le_bytes());
        assert!(r.push(&bad, 0).is_err());
        assert_eq!(r.stats().fragments_invalid, 1);
    }
}

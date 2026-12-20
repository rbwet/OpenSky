//! Reassembles video fragments into frames, without ever waiting.
//!
//! Video is a chain of P-frames hanging off the last keyframe, so a frame is only
//! useful if every frame since that keyframe was decoded. The policy is strict
//! and latency-first:
//!
//! * A complete frame is delivered immediately if it is a (well-formed)
//!   keyframe, or if the chain is intact and it is exactly `last_delivered + 1`.
//! * Anything else breaks the chain: the frame is dropped and the caller is told
//!   to request a keyframe. Nothing is buffered "in case" missing packets arrive.
//! * While the chain is broken the request is **repeated** on a timer, because
//!   the keyframe sent in response travels over the same lossy datagrams and may
//!   itself be lost.
//! * A partially received frame that stalls is declared lost, so a tail drop
//!   followed by a static screen still recovers.
//!
//! Two pieces of state are kept deliberately separate:
//!
//! * `watermark` — every frame id at or below it is finished business
//!   (delivered, lost or abandoned); late fragments for those ids are ignored.
//! * `last_delivered` + `chain_ok` — what the decoder has actually been given.
//!
//! Invariant: `chain_ok` implies `watermark == last_delivered`. Every event that
//! moves the watermark past an undelivered frame also clears `chain_ok`.

use crate::nal::{self, Verdict};
use crate::wire::{parse_frame, FragHeader, WireError, MAX_FRAME_BYTES};

/// How many frames may be partially assembled at once. Fragments of consecutive
/// frames interleave only under reordering, so this stays tiny.
const MAX_IN_FLIGHT: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// A decodable frame. `payload` is the reassembled frame (see [`crate::wire::parse_frame`]).
    Frame { frame_id: u32, keyframe: bool, payload: Vec<u8> },
    /// The reference chain is broken; ask the host for a keyframe now.
    NeedKeyframe,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub frames_delivered: u64,
    /// Frames abandoned incomplete, malformed, or skipped because the chain was broken.
    pub frames_lost: u64,
    pub fragments_received: u64,
    pub fragments_invalid: u64,
    pub fragments_stale: u64,
    pub keyframe_requests: u64,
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

    fn agrees_with(&self, h: &FragHeader) -> bool {
        self.frag_count == h.frag_count && self.frag_size == h.frag_size && self.keyframe == h.is_keyframe()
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
    watermark: Option<u32>,
    last_delivered: Option<u32>,
    chain_ok: bool,
    /// Newest frame id seen in any fragment.
    newest_seen: Option<u32>,
    stall_deadline_us: u64,
    retry_us: u64,
    created_us: u64,
    /// When a keyframe was last requested for the current break, if at all.
    last_request_us: Option<u64>,
    stats: Stats,
}

impl Reassembler {
    /// * `stall_deadline_us` — how long an incomplete frame may sit before it is
    ///   declared lost. A frame's fragments are sent back to back, so a few tens
    ///   of milliseconds is generous.
    /// * `retry_us` — how often to re-request a keyframe while the chain is
    ///   broken. Should comfortably exceed one round trip plus an encode.
    /// * `now_us` — the current time on the clock later passed to `push`/`poll`.
    pub fn new(stall_deadline_us: u64, retry_us: u64, now_us: u64) -> Self {
        Self {
            partials: Vec::with_capacity(MAX_IN_FLIGHT),
            watermark: None,
            last_delivered: None,
            chain_ok: false,
            newest_seen: None,
            stall_deadline_us,
            retry_us: retry_us.max(1),
            created_us: now_us,
            last_request_us: None,
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Id of the newest frame handed to the decoder.
    pub fn last_delivered(&self) -> Option<u32> {
        self.last_delivered
    }

    /// True while frames are being discarded pending a keyframe (including
    /// before the very first keyframe).
    pub fn waiting_for_keyframe(&self) -> bool {
        !self.chain_ok
    }

    /// Adjusts the keyframe re-request interval (e.g. as the RTT estimate changes).
    pub fn set_retry_us(&mut self, retry_us: u64) {
        self.retry_us = retry_us.max(1);
    }

    fn emit_request(&mut self, now_us: u64) -> Option<Output> {
        self.last_request_us = Some(now_us);
        self.stats.keyframe_requests += 1;
        Some(Output::NeedKeyframe)
    }

    /// Records that the chain is (still) broken. A fresh break is reported at
    /// once; an existing one only when the retry interval has elapsed.
    fn chain_broken(&mut self, now_us: u64) -> Option<Output> {
        let fresh = self.chain_ok;
        self.chain_ok = false;
        match self.last_request_us {
            Some(t) if !fresh && now_us.saturating_sub(t) < self.retry_us => None,
            _ => self.emit_request(now_us),
        }
    }

    fn advance_watermark(&mut self, id: u32) {
        if self.watermark.is_none_or(|w| newer(id, w)) {
            self.watermark = Some(id);
        }
    }

    /// Feeds one video datagram. `now_us` is any monotonic clock.
    ///
    /// `Err` means the datagram itself was malformed and was ignored.
    pub fn push(&mut self, dgram: &[u8], now_us: u64) -> Result<Option<Output>, WireError> {
        let (h, payload) = match FragHeader::parse(dgram) {
            Ok(v) => v,
            Err(e) => {
                self.stats.fragments_invalid += 1;
                return Err(e);
            }
        };
        self.stats.fragments_received += 1;

        if self.watermark.is_some_and(|w| !newer(h.frame_id, w)) {
            self.stats.fragments_stale += 1;
            return Ok(None);
        }
        if self.newest_seen.is_none_or(|n| newer(h.frame_id, n)) {
            self.newest_seen = Some(h.frame_id);
        }

        let mut pending: Option<Output> = None;
        let idx = match self.partials.iter().position(|p| p.frame_id == h.frame_id) {
            Some(i) => {
                if !self.partials[i].agrees_with(&h) {
                    // Fragments of one frame that contradict each other: the
                    // frame cannot be trusted. Abandon it outright.
                    self.stats.fragments_invalid += 1;
                    self.stats.frames_lost += 1;
                    self.partials.swap_remove(i);
                    self.advance_watermark(h.frame_id);
                    return Ok(self.chain_broken(now_us));
                }
                i
            }
            None => {
                if self.partials.len() == MAX_IN_FLIGHT {
                    // Too many frames in flight: the oldest is not going to
                    // complete in time. Abandoning it breaks the chain, and that
                    // must be recorded *before* this fragment can complete a frame.
                    let oldest = (0..self.partials.len())
                        .min_by_key(|&i| self.partials[i].frame_id.wrapping_sub(h.frame_id) as i32)
                        .expect("partials is non-empty");
                    if !newer(h.frame_id, self.partials[oldest].frame_id) {
                        // The incoming fragment is itself older than everything in flight.
                        self.stats.fragments_stale += 1;
                        return Ok(None);
                    }
                    let evicted = self.partials.swap_remove(oldest);
                    self.stats.frames_lost += 1;
                    self.advance_watermark(evicted.frame_id);
                    pending = self.chain_broken(now_us);
                    if !newer(h.frame_id, evicted.frame_id) {
                        // Unreachable given the check above, but never resurrect
                        // a frame at or below the watermark.
                        return Ok(pending);
                    }
                }
                self.partials.push(Partial::new(&h, now_us));
                self.partials.len() - 1
            }
        };

        if !self.partials[idx].add(&h, payload) {
            return Ok(pending);
        }
        // A delivered frame supersedes a pending request (a keyframe healed the
        // chain); otherwise report whichever request is outstanding.
        Ok(self.complete(idx, now_us).or(pending))
    }

    fn complete(&mut self, idx: usize, now_us: u64) -> Option<Output> {
        let done = self.partials.swap_remove(idx);
        let frame_id = done.frame_id;
        let keyframe = done.keyframe;

        // Older in-flight frames can no longer be delivered in order.
        let before = self.partials.len();
        self.partials.retain(|p| newer(p.frame_id, frame_id));
        self.stats.frames_lost += (before - self.partials.len()) as u64;
        self.advance_watermark(frame_id);

        let payload = done.finish();
        // Look inside the bitstream before the frame can affect chain state.
        // The header's keyframe flag is only a claim: recovery is declared
        // solely when the access unit really is a random-access picture with
        // the parameter sets needed to start a decoder from nothing. Valid
        // parameter sets in front of a dependent picture do not qualify.
        let verdict = if payload.len() > MAX_FRAME_BYTES {
            Verdict::Malformed
        } else {
            match parse_frame(&payload) {
                Ok(f) => nal::inspect(f.meta.codec, &f.param_sets, f.data),
                Err(_) => Verdict::Malformed,
            }
        };
        // A frame whose flag disagrees with its contents is not trusted either way.
        let consistent = match verdict {
            Verdict::Keyframe => keyframe,
            Verdict::Dependent => !keyframe,
            Verdict::Malformed => false,
        };
        if !consistent {
            self.stats.frames_lost += 1;
            return self.chain_broken(now_us);
        }

        let in_order = self.chain_ok && self.last_delivered.is_some_and(|last| frame_id == last.wrapping_add(1));
        if keyframe || in_order {
            self.chain_ok = true;
            self.last_request_us = None;
            self.last_delivered = Some(frame_id);
            self.stats.frames_delivered += 1;
            return Some(Output::Frame { frame_id, keyframe, payload });
        }

        // A P-frame whose reference we never decoded.
        self.stats.frames_lost += 1;
        self.chain_broken(now_us)
    }

    /// Call periodically (every few milliseconds). Declares stalled partial
    /// frames lost and re-requests a keyframe while the chain stays broken.
    pub fn poll(&mut self, now_us: u64) -> Option<Output> {
        let deadline = self.stall_deadline_us;
        let mut dropped = 0u64;
        let mut newest_dropped: Option<u32> = None;
        let mut dropped_keyframe = false;
        self.partials.retain(|p| {
            if now_us.saturating_sub(p.first_seen_us) <= deadline {
                return true;
            }
            dropped += 1;
            dropped_keyframe |= p.keyframe;
            if newest_dropped.is_none_or(|n| newer(p.frame_id, n)) {
                newest_dropped = Some(p.frame_id);
            }
            false
        });
        if let Some(id) = newest_dropped {
            self.stats.frames_lost += dropped;
            self.advance_watermark(id);
            if dropped_keyframe {
                // The keyframe that was supposed to heal the chain died in
                // transit: ask again immediately rather than waiting out the timer.
                self.chain_ok = false;
                return self.emit_request(now_us);
            }
            return self.chain_broken(now_us);
        }

        if self.chain_ok {
            return None;
        }
        // Still broken and nothing in flight is going to fix it: retry.
        let since = now_us.saturating_sub(self.last_request_us.unwrap_or(self.created_us));
        if since >= self.retry_us {
            self.emit_request(now_us)
        } else {
            None
        }
    }

    /// The host says `host_last` is the newest frame it has sent. If no fragment
    /// of it ever arrived (a whole frame vanished and the screen then went
    /// static) the chain is broken even though nothing looks wrong locally.
    ///
    /// The host's report travels on a reliable stream and can overtake the
    /// datagrams it describes, so callers should only pass a report that has
    /// been outstanding for a few tens of milliseconds.
    pub fn note_host_progress(&mut self, host_last: u32, now_us: u64) -> Option<Output> {
        if self.newest_seen.is_some_and(|seen| !newer(host_last, seen)) {
            return None;
        }
        self.newest_seen = Some(host_last);
        if self.watermark.is_some_and(|w| !newer(host_last, w)) {
            return None;
        }
        self.advance_watermark(host_last);
        self.stats.frames_lost += 1;
        self.chain_broken(now_us)
    }

    /// Marks the chain broken from the outside (the decoder rejected a frame the
    /// reassembler considered fine). Returns `Some(NeedKeyframe)` if a request
    /// should be sent now.
    pub fn decoder_failed(&mut self, now_us: u64) -> Option<Output> {
        self.chain_broken(now_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::Codec;
    use crate::wire::{fragment_frame, write_frame_prefix, FrameMeta};

    const STALL: u64 = 50_000;
    const RETRY: u64 = 150_000;

    fn meta(codec: Codec) -> FrameMeta {
        FrameMeta {
            codec,
            width: 640,
            height: 360,
            display_us: 1,
            captured_delta_us: 0,
            encode_start_delta_us: 0,
            encode_end_delta_us: 0,
        }
    }

    const SPS: &[u8] = &[0x67, 1, 2, 3];
    const PPS: &[u8] = &[0x68, 4];

    /// One H.264 slice NAL (IDR or non-IDR) of `len` bytes, AVCC-framed.
    fn slice(id: u32, idr: bool, len: usize) -> Vec<u8> {
        let len = len.max(2);
        let mut au = (len as u32).to_be_bytes().to_vec();
        au.push(if idr { 0x65 } else { 0x41 });
        au.extend((1..len).map(|i| (i as u32).wrapping_mul(31).wrapping_add(id) as u8));
        au
    }

    /// A well-formed H.264 frame payload: a real keyframe (parameter sets + IDR
    /// slice) or a real P-frame, with roughly `len` bytes of slice data.
    fn payload(id: u32, key: bool, len: usize) -> Vec<u8> {
        let mut p = Vec::new();
        let sets: &[&[u8]] = if key { &[SPS, PPS] } else { &[] };
        write_frame_prefix(&meta(Codec::H264), sets, &mut p);
        p.extend(slice(id, key, len));
        p
    }

    fn split(id: u32, key: bool, body: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        fragment_frame(id, key, &[body], FragHeader::LEN + 100, |d| {
            out.push(d);
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        out
    }

    fn frags(id: u32, key: bool, len: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
        let body = payload(id, key, len);
        (split(id, key, &body), body)
    }

    fn new() -> Reassembler {
        Reassembler::new(STALL, RETRY, 0)
    }

    fn feed_at(r: &mut Reassembler, dgrams: &[Vec<u8>], now: u64) -> Vec<Output> {
        dgrams.iter().filter_map(|d| r.push(d, now).unwrap()).collect()
    }

    fn feed(r: &mut Reassembler, dgrams: &[Vec<u8>]) -> Vec<Output> {
        feed_at(r, dgrams, 0)
    }

    fn frame(id: u32, key: bool, body: Vec<u8>) -> Output {
        Output::Frame { frame_id: id, keyframe: key, payload: body }
    }

    #[test]
    fn in_order_delivery() {
        let mut r = new();
        assert!(r.waiting_for_keyframe(), "nothing is decodable before the first keyframe");
        let (k, kb) = frags(0, true, 950);
        let (p, pb) = frags(1, false, 40);
        assert_eq!(feed(&mut r, &k), vec![frame(0, true, kb)]);
        assert!(!r.waiting_for_keyframe());
        assert_eq!(feed(&mut r, &p), vec![frame(1, false, pb)]);
        assert_eq!(r.stats().frames_delivered, 2);
        assert_eq!(r.stats().frames_lost, 0);
        assert_eq!(r.stats().keyframe_requests, 0);
        assert_eq!(r.last_delivered(), Some(1));
    }

    #[test]
    fn reordered_fragments_within_a_frame() {
        let mut r = new();
        let (mut k, kb) = frags(5, true, 777);
        k.reverse();
        assert_eq!(feed(&mut r, &k), vec![frame(5, true, kb)]);
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut r = new();
        let (k, kb) = frags(0, true, 350);
        let mut twice = k.clone();
        twice.insert(1, k[0].clone());
        assert_eq!(feed(&mut r, &twice), vec![frame(0, true, kb)]);
        // Late duplicates of a delivered frame are stale.
        assert_eq!(feed(&mut r, &k), vec![]);
        assert_eq!(r.stats().fragments_stale, k.len() as u64);
    }

    #[test]
    fn first_frame_must_be_a_keyframe() {
        let mut r = new();
        let (p, _) = frags(10, false, 50);
        assert_eq!(feed(&mut r, &p), vec![Output::NeedKeyframe]);
        let (p2, _) = frags(11, false, 50);
        assert_eq!(feed(&mut r, &p2), vec![], "no second request inside the retry interval");
        let (k, kb) = frags(12, true, 50);
        assert_eq!(feed(&mut r, &k), vec![frame(12, true, kb)]);
        assert!(!r.waiting_for_keyframe());
    }

    #[test]
    fn lost_frame_breaks_chain_until_keyframe() {
        let mut r = new();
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
        assert_eq!(feed(&mut r, &k4), vec![frame(4, true, kb)]);
        let (p5, pb) = frags(5, false, 300);
        assert_eq!(feed(&mut r, &p5), vec![frame(5, false, pb)]);
        assert_eq!(r.stats().frames_delivered, 3);
        assert_eq!(r.stats().frames_lost, 3); // 1 (incomplete), 2 and 3 (broken chain)
    }

    /// Regression: evicting an incomplete frame must break the chain *before*
    /// the fragment that caused the eviction can complete its own frame.
    #[test]
    fn eviction_does_not_let_the_next_p_frame_through() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        // Frames 1, 3, 4, 5 are each left incomplete: four partials in flight.
        for id in [1u32, 3, 4, 5] {
            let (p, _) = frags(id, false, 300);
            assert_eq!(feed(&mut r, &p[..p.len() - 1]), vec![]);
        }
        // Frame 2 arrives whole in a single datagram. That evicts frame 1, which
        // was never decoded, so frame 2 (a P-frame referencing 1) is undecodable.
        let (p2, _) = frags(2, false, 10);
        assert_eq!(p2.len(), 1);
        assert_eq!(feed(&mut r, &p2), vec![Output::NeedKeyframe]);
        assert!(r.waiting_for_keyframe());
        assert_eq!(r.last_delivered(), Some(0));
    }

    #[test]
    fn eviction_by_a_complete_keyframe_recovers_immediately() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        for id in [1u32, 3, 4, 5] {
            let (p, _) = frags(id, false, 300);
            feed(&mut r, &p[..p.len() - 1]);
        }
        // Same situation, but frame 2 is a keyframe: it is self-contained, so
        // it is delivered and the chain is whole again.
        let (k2, kb) = frags(2, true, 10);
        assert_eq!(k2.len(), 1);
        assert_eq!(feed(&mut r, &k2), vec![frame(2, true, kb)]);
        assert!(!r.waiting_for_keyframe());
        // Frames 3-5 were in flight and newer; 3 can still complete in order.
        let (p3, p3b) = frags(3, false, 300);
        assert_eq!(feed(&mut r, &p3[p3.len() - 1..]), vec![frame(3, false, p3b)]);
    }

    #[test]
    fn stalled_partial_frame_times_out() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        let (p1, _) = frags(1, false, 300);
        r.push(&p1[0], 1_000).unwrap();
        assert_eq!(r.poll(40_000), None, "not stalled yet");
        assert_eq!(r.poll(60_000), Some(Output::NeedKeyframe));
        assert_eq!(r.poll(70_000), None, "inside the retry interval");
        // The rest of frame 1 arriving now is stale.
        assert_eq!(feed_at(&mut r, &p1[1..], 70_000), vec![]);
        assert!(r.waiting_for_keyframe());
    }

    /// The keyframe sent in response to a request is itself partially lost.
    #[test]
    fn partially_lost_recovery_keyframe_is_requested_again_at_once() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        let (p2, _) = frags(2, false, 50);
        assert_eq!(feed_at(&mut r, &p2, 1_000), vec![Output::NeedKeyframe]); // frame 1 vanished

        // The recovery keyframe (frame 3) arrives minus one fragment.
        let (k3, _) = frags(3, true, 300);
        assert_eq!(feed_at(&mut r, &k3[..k3.len() - 1], 20_000), vec![]);
        // Well inside the retry interval, but a dead recovery keyframe is
        // re-requested the moment it is given up on.
        assert_eq!(r.poll(60_000), None, "keyframe partial not stalled yet (first seen at 20 ms)");
        assert_eq!(r.poll(71_000), Some(Output::NeedKeyframe));
        assert_eq!(r.stats().keyframe_requests, 2);

        // P-frames that follow change nothing...
        let (p4, _) = frags(4, false, 50);
        assert_eq!(feed_at(&mut r, &p4, 80_000), vec![]);
        // ...and the second recovery keyframe heals the chain.
        let (k5, kb) = frags(5, true, 300);
        assert_eq!(feed_at(&mut r, &k5, 90_000), vec![frame(5, true, kb)]);
        assert_eq!(r.poll(1_000_000), None, "no requests once healthy");
    }

    /// The keyframe sent in response to a request is lost entirely, and the
    /// screen is static so nothing else arrives.
    #[test]
    fn completely_lost_recovery_keyframe_is_retried_on_a_timer() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        let (p2, _) = frags(2, false, 50);
        assert_eq!(feed_at(&mut r, &p2, 1_000), vec![Output::NeedKeyframe]);

        let mut requests = Vec::new();
        let mut now = 1_000;
        while now + 5_000 < 1_000 + 5 * RETRY {
            now += 5_000;
            if r.poll(now) == Some(Output::NeedKeyframe) {
                requests.push(now);
            }
        }
        assert_eq!(requests.len(), 4, "one retry per interval, forever: {requests:?}");
        assert!(requests.windows(2).all(|w| w[1] - w[0] == RETRY));
        assert_eq!(requests[0], 1_000 + RETRY);

        let (k9, kb) = frags(9, true, 300);
        assert_eq!(feed_at(&mut r, &k9, now), vec![frame(9, true, kb)]);
        assert_eq!(r.poll(now + 10 * RETRY), None);
    }

    #[test]
    fn missing_first_keyframe_is_requested_after_the_retry_interval() {
        let mut r = Reassembler::new(STALL, RETRY, 1_000_000);
        assert_eq!(r.poll(1_000_000 + RETRY - 1), None, "give the host's initial keyframe time to arrive");
        assert_eq!(r.poll(1_000_000 + RETRY), Some(Output::NeedKeyframe));
        assert_eq!(r.poll(1_000_000 + RETRY + 10), None);
        assert_eq!(r.poll(1_000_000 + 2 * RETRY), Some(Output::NeedKeyframe));
    }

    #[test]
    fn host_progress_reveals_a_vanished_frame() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        assert_eq!(r.note_host_progress(0, 10), None);
        // Frame 1 was sent but every fragment was lost.
        assert_eq!(r.note_host_progress(1, 20), Some(Output::NeedKeyframe));
        assert_eq!(r.note_host_progress(1, 30), None);
        // Its fragments turning up later are stale: the frame was written off.
        let (p1, _) = frags(1, false, 50);
        assert_eq!(feed_at(&mut r, &p1, 40), vec![]);
        let (k2, kb) = frags(2, true, 300);
        assert_eq!(feed_at(&mut r, &k2, 50), vec![frame(2, true, kb)]);
    }

    #[test]
    fn decoder_failure_breaks_the_chain() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        assert_eq!(r.decoder_failed(1_000), Some(Output::NeedKeyframe));
        assert_eq!(r.decoder_failed(2_000), None);
        let (p1, _) = frags(1, false, 50);
        assert_eq!(feed_at(&mut r, &p1, 3_000), vec![], "in-order P-frame is refused while broken");
    }

    #[test]
    fn frame_ids_wrap() {
        let mut r = new();
        let (k, _) = frags(u32::MAX, true, 120);
        assert_eq!(feed(&mut r, &k).len(), 1);
        let (p, pb) = frags(0, false, 120);
        assert_eq!(feed(&mut r, &p), vec![frame(0, false, pb)]);
    }

    #[test]
    fn too_many_in_flight_frames_evicts_oldest() {
        let mut r = new();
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
        assert_eq!(r.stats().frames_lost, 1);
    }

    #[test]
    fn contradictory_fragments_abandon_the_frame() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);

        // Different fragment count for the same frame.
        let (p1, _) = frags(1, false, 300);
        r.push(&p1[0], 0).unwrap();
        let mut bad = p1[1].clone();
        bad[8..10].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(r.push(&bad, 0).unwrap(), Some(Output::NeedKeyframe));
        assert_eq!(r.stats().fragments_invalid, 1);
        // The frame is written off entirely; its honest fragments are now stale.
        assert_eq!(feed(&mut r, &p1[1..]), vec![]);
        assert!(r.waiting_for_keyframe());
    }

    /// A P-frame must not be promotable to a keyframe by one lying fragment.
    #[test]
    fn mixed_keyframe_flags_cannot_fake_a_keyframe() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        r.decoder_failed(0); // chain broken; only a real keyframe may heal it

        let (p, _) = frags(1, false, 300);
        let mut first = p[0].clone();
        first[1] = crate::wire::FLAG_KEYFRAME; // first-arriving fragment claims "keyframe"
        assert_eq!(r.push(&first, 10).unwrap(), None);
        // The next fragment (honestly a P-frame) contradicts it.
        assert_eq!(r.push(&p[1], 10).unwrap(), None, "request already outstanding; frame abandoned");
        assert_eq!(feed_at(&mut r, &p[2..], 10), vec![]);
        assert!(r.waiting_for_keyframe());
        assert_eq!(r.stats().frames_delivered, 1);
    }

    /// A frame flagged as a keyframe but lacking parameter sets is not something
    /// a decoder can start from, so it must not clear the recovery state.
    #[test]
    fn keyframe_without_parameter_sets_does_not_heal_the_chain() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        r.decoder_failed(0);

        let body = payload(1, false, 300); // no parameter sets...
        let fake = split(1, true, &body); // ...but every fragment says keyframe
        assert_eq!(feed_at(&mut r, &fake, 10), vec![]);
        assert!(r.waiting_for_keyframe());

        // An IDR slice with no parameter sets cannot start a decoder either.
        let mut bare_idr = Vec::new();
        write_frame_prefix(&meta(Codec::H264), &[], &mut bare_idr);
        bare_idr.extend(slice(2, true, 100));
        assert_eq!(feed_at(&mut r, &split(2, true, &bare_idr), 20), vec![]);
        assert!(r.waiting_for_keyframe());

        let (k3, kb) = frags(3, true, 300);
        assert_eq!(feed_at(&mut r, &k3, 30), vec![frame(3, true, kb)]);
    }

    /// The subtle one: every fragment says "keyframe", and the frame carries
    /// perfectly valid SPS/PPS copied from an earlier keyframe — but the picture
    /// itself is an ordinary P-frame. It must not be accepted as recovery.
    #[test]
    fn real_parameter_sets_on_a_dependent_picture_do_not_heal_the_chain() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        r.decoder_failed(0);

        let mut disguised = Vec::new();
        write_frame_prefix(&meta(Codec::H264), &[SPS, PPS], &mut disguised);
        disguised.extend(slice(1, false, 200)); // non-IDR slice
        assert_eq!(feed_at(&mut r, &split(1, true, &disguised), 10), vec![]);
        assert!(r.waiting_for_keyframe());
        assert_eq!(r.last_delivered(), Some(0));

        // Parameter sets of the wrong NAL type are refused too.
        let mut wrong_sets = Vec::new();
        write_frame_prefix(&meta(Codec::H264), &[&[1, 2, 3], &[4, 5]], &mut wrong_sets);
        wrong_sets.extend(slice(2, true, 200));
        assert_eq!(feed_at(&mut r, &split(2, true, &wrong_sets), 20), vec![]);
        assert!(r.waiting_for_keyframe());

        // And a keyframe whose access unit has a corrupt AVCC length.
        let mut bad_len = Vec::new();
        write_frame_prefix(&meta(Codec::H264), &[SPS, PPS], &mut bad_len);
        bad_len.extend_from_slice(&[0, 0, 9, 9, 0x65, 1, 2]);
        assert_eq!(feed_at(&mut r, &split(3, true, &bad_len), 30), vec![]);
        assert!(r.waiting_for_keyframe());

        let (k4, kb) = frags(4, true, 300);
        assert_eq!(feed_at(&mut r, &k4, 40), vec![frame(4, true, kb)]);
        assert_eq!(r.stats().frames_delivered, 2);
    }

    /// A "keyframe" whose NAL units are nothing but headers has valid framing
    /// and the right type bits, but there is no picture in it. Recovery must
    /// not be declared, and the request timer has to keep running.
    #[test]
    fn header_only_keyframe_leaves_recovery_pending() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        assert_eq!(r.decoder_failed(1_000), Some(Output::NeedKeyframe));

        let mut hollow = Vec::new();
        write_frame_prefix(&meta(Codec::H264), &[&[0x67], &[0x68]], &mut hollow);
        hollow.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        assert_eq!(feed_at(&mut r, &split(1, true, &hollow), 2_000), vec![]);
        assert!(r.waiting_for_keyframe(), "a hollow keyframe heals nothing");
        assert_eq!(r.last_delivered(), Some(0));

        // The retry timer was not reset by it: the next request goes out on schedule.
        assert_eq!(r.poll(1_000 + RETRY - 1), None);
        assert_eq!(r.poll(1_000 + RETRY), Some(Output::NeedKeyframe));

        // Same for HEVC with an invalid (zero) temporal id in the IDR header.
        let mut bad_hevc = Vec::new();
        write_frame_prefix(&meta(Codec::Hevc), &[&[32 << 1, 1, 9], &[33 << 1, 1, 9], &[34 << 1, 1, 9]], &mut bad_hevc);
        bad_hevc.extend_from_slice(&[0, 0, 0, 3, 19 << 1, 0, 0xaf]);
        assert_eq!(feed_at(&mut r, &split(2, true, &bad_hevc), 1_000 + RETRY + 10), vec![]);
        assert!(r.waiting_for_keyframe());

        let (k3, kb) = frags(3, true, 300);
        assert_eq!(feed_at(&mut r, &k3, 1_000 + RETRY + 20), vec![frame(3, true, kb)]);
        assert!(!r.waiting_for_keyframe());
    }

    /// The reverse mislabelling: a real keyframe sent with the keyframe flag
    /// clear is not delivered as a P-frame (its flag and contents disagree).
    #[test]
    fn unflagged_keyframe_is_not_trusted() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        let body = payload(1, true, 100);
        assert_eq!(feed(&mut r, &split(1, false, &body)), vec![Output::NeedKeyframe]);
    }

    #[test]
    fn unparseable_frame_breaks_the_chain() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        // In order and complete, but the payload is garbage.
        let junk = split(1, false, &[0xFF; 40]);
        assert_eq!(feed(&mut r, &junk), vec![Output::NeedKeyframe]);
        let (p2, _) = frags(2, false, 50);
        assert_eq!(feed(&mut r, &p2), vec![], "frame 2 depends on the frame we rejected");
    }

    #[test]
    fn malformed_datagrams_are_errors_and_change_nothing() {
        let mut r = new();
        let (k, _) = frags(0, true, 300);
        feed(&mut r, &k);
        assert!(r.push(&[], 0).is_err());
        assert!(r.push(&[1, 0, 0], 0).is_err());
        assert!(r.push(&[2; 40], 0).is_err(), "audio kind byte");
        assert_eq!(r.stats().fragments_invalid, 3);
        assert!(!r.waiting_for_keyframe());
        let (p, pb) = frags(1, false, 40);
        assert_eq!(feed(&mut r, &p), vec![frame(1, false, pb)]);
    }
}

//! Datagram formats. All integers are little-endian.
//!
//! ```text
//! video fragment:  kind=1 | flags | frame_id:u32 | frag_index:u16 | frag_count:u16 | frag_size:u16 | payload
//! audio packet:    kind=2 | codec | seq:u32 | capture_us:u64 | payload
//! ```
//!
//! The reassembled payload of a video frame is a [`FrameMeta`] prefix, the
//! codec parameter sets (keyframes only) and then the access unit in AVCC form
//! (each NAL unit prefixed by its 4-byte big-endian length).

use crate::msg::Codec;
use std::ops::ControlFlow;

pub const KIND_VIDEO: u8 = 1;
pub const KIND_AUDIO: u8 = 2;

pub const FLAG_KEYFRAME: u8 = 1 << 0;

/// Upper bound on a reassembled frame; anything larger is treated as corrupt.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireError {
    #[error("datagram too short")]
    Truncated,
    #[error("unknown datagram kind {0}")]
    UnknownKind(u8),
    #[error("invalid field: {0}")]
    Invalid(&'static str),
}

/// Header carried by every video fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragHeader {
    pub flags: u8,
    pub frame_id: u32,
    pub frag_index: u16,
    pub frag_count: u16,
    /// Payload size of every fragment except the last, so a fragment's offset in
    /// the frame is `frag_index * frag_size` regardless of arrival order.
    pub frag_size: u16,
}

impl FragHeader {
    pub const LEN: usize = 12;

    pub fn is_keyframe(&self) -> bool {
        self.flags & FLAG_KEYFRAME != 0
    }

    pub fn write(&self, out: &mut [u8]) {
        out[0] = KIND_VIDEO;
        out[1] = self.flags;
        out[2..6].copy_from_slice(&self.frame_id.to_le_bytes());
        out[6..8].copy_from_slice(&self.frag_index.to_le_bytes());
        out[8..10].copy_from_slice(&self.frag_count.to_le_bytes());
        out[10..12].copy_from_slice(&self.frag_size.to_le_bytes());
    }

    /// Parses a video fragment, returning the header and its payload.
    pub fn parse(dgram: &[u8]) -> Result<(Self, &[u8]), WireError> {
        if dgram.len() < Self::LEN {
            return Err(WireError::Truncated);
        }
        if dgram[0] != KIND_VIDEO {
            return Err(WireError::UnknownKind(dgram[0]));
        }
        let h = FragHeader {
            flags: dgram[1],
            frame_id: u32::from_le_bytes(dgram[2..6].try_into().unwrap()),
            frag_index: u16::from_le_bytes(dgram[6..8].try_into().unwrap()),
            frag_count: u16::from_le_bytes(dgram[8..10].try_into().unwrap()),
            frag_size: u16::from_le_bytes(dgram[10..12].try_into().unwrap()),
        };
        let payload = &dgram[Self::LEN..];
        if h.flags & !FLAG_KEYFRAME != 0 {
            return Err(WireError::Invalid("unknown flags"));
        }
        if h.frag_count == 0 || h.frag_index >= h.frag_count {
            return Err(WireError::Invalid("fragment index out of range"));
        }
        if h.frag_size == 0 || payload.is_empty() || payload.len() > h.frag_size as usize {
            return Err(WireError::Invalid("fragment size"));
        }
        if h.frag_index + 1 < h.frag_count && payload.len() != h.frag_size as usize {
            return Err(WireError::Invalid("short non-final fragment"));
        }
        // Every fragment but the last is full, so the frame is at least this
        // long; this is the same bound the sender applies in `fragment_frame`.
        if (h.frag_count as usize - 1) * h.frag_size as usize >= MAX_FRAME_BYTES {
            return Err(WireError::Invalid("frame too large"));
        }
        Ok((h, payload))
    }
}

/// Splits `parts` (logically concatenated) into fragments of at most
/// `max_datagram` bytes and hands each finished datagram to `emit`.
///
/// `emit` may return `ControlFlow::Break` to stop early (e.g. the connection
/// died); no further fragments are built after that.
///
/// Returns the number of fragments the frame consists of, or `None` if the
/// frame cannot be represented (datagram budget too small, or the frame is
/// absurdly large).
pub fn fragment_frame(
    frame_id: u32,
    keyframe: bool,
    parts: &[&[u8]],
    max_datagram: usize,
    mut emit: impl FnMut(Vec<u8>) -> ControlFlow<()>,
) -> Option<usize> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    if total == 0 || total > MAX_FRAME_BYTES || max_datagram <= FragHeader::LEN {
        return None;
    }
    let frag_size = (max_datagram - FragHeader::LEN).min(u16::MAX as usize);
    let count = total.div_ceil(frag_size);
    if count > u16::MAX as usize {
        return None;
    }
    let flags = if keyframe { FLAG_KEYFRAME } else { 0 };

    let mut part_idx = 0usize;
    let mut part_off = 0usize;
    let mut remaining = total;
    for index in 0..count {
        let this = remaining.min(frag_size);
        let mut dgram = vec![0u8; FragHeader::LEN];
        dgram.reserve_exact(this);
        FragHeader { flags, frame_id, frag_index: index as u16, frag_count: count as u16, frag_size: frag_size as u16 }
            .write(&mut dgram);
        let mut need = this;
        while need > 0 {
            let part = parts[part_idx];
            let take = need.min(part.len() - part_off);
            dgram.extend_from_slice(&part[part_off..part_off + take]);
            part_off += take;
            need -= take;
            if part_off == part.len() {
                part_idx += 1;
                part_off = 0;
            }
        }
        remaining -= this;
        if emit(dgram).is_break() {
            break;
        }
    }
    Some(count)
}

/// Per-frame metadata at the start of a reassembled video frame.
///
/// Timestamps are on the **host** clock. `display_us` is when the frame's
/// content was composited (ScreenCaptureKit's presentation timestamp); the
/// deltas are microseconds after that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub display_us: u64,
    /// Capture callback delivered the frame to us.
    pub captured_delta_us: u32,
    /// Frame submitted to the hardware encoder.
    pub encode_start_delta_us: u32,
    /// Encoder produced the access unit; fragmentation and send start here.
    pub encode_end_delta_us: u32,
}

impl FrameMeta {
    pub const LEN: usize = 26;

    // Saturating: these fields come off the network and must never panic.
    pub fn captured_us(&self) -> u64 {
        self.display_us.saturating_add(self.captured_delta_us as u64)
    }
    pub fn encode_start_us(&self) -> u64 {
        self.display_us.saturating_add(self.encode_start_delta_us as u64)
    }
    pub fn encode_end_us(&self) -> u64 {
        self.display_us.saturating_add(self.encode_end_delta_us as u64)
    }

    /// Clamps a host-clock timestamp into a delta from `display_us`.
    pub fn delta(display_us: u64, t_us: u64) -> u32 {
        t_us.saturating_sub(display_us).min(u32::MAX as u64) as u32
    }
}

/// Serialises the frame prefix: [`FrameMeta`] followed by the parameter sets.
pub fn write_frame_prefix(meta: &FrameMeta, param_sets: &[&[u8]], out: &mut Vec<u8>) {
    out.push(meta.codec as u8);
    out.push(param_sets.len().min(u8::MAX as usize) as u8);
    out.extend_from_slice(&meta.width.to_le_bytes());
    out.extend_from_slice(&meta.height.to_le_bytes());
    out.extend_from_slice(&meta.display_us.to_le_bytes());
    out.extend_from_slice(&meta.captured_delta_us.to_le_bytes());
    out.extend_from_slice(&meta.encode_start_delta_us.to_le_bytes());
    out.extend_from_slice(&meta.encode_end_delta_us.to_le_bytes());
    for ps in param_sets.iter().take(u8::MAX as usize) {
        out.extend_from_slice(&(ps.len().min(u16::MAX as usize) as u16).to_le_bytes());
        out.extend_from_slice(&ps[..ps.len().min(u16::MAX as usize)]);
    }
}

/// A reassembled video frame, borrowed from its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFrame<'a> {
    pub meta: FrameMeta,
    /// SPS/PPS (H.264) or VPS/SPS/PPS (HEVC), raw NAL units without start codes.
    /// Empty for non-keyframes.
    pub param_sets: Vec<&'a [u8]>,
    /// The access unit in AVCC form.
    pub data: &'a [u8],
}

pub fn parse_frame(payload: &[u8]) -> Result<ParsedFrame<'_>, WireError> {
    if payload.len() < FrameMeta::LEN {
        return Err(WireError::Truncated);
    }
    let codec = Codec::from_u8(payload[0]).ok_or(WireError::Invalid("codec"))?;
    let ps_count = payload[1] as usize;
    let u16_at = |o: usize| u16::from_le_bytes(payload[o..o + 2].try_into().unwrap());
    let u32_at = |o: usize| u32::from_le_bytes(payload[o..o + 4].try_into().unwrap());
    let meta = FrameMeta {
        codec,
        width: u16_at(2),
        height: u16_at(4),
        display_us: u64::from_le_bytes(payload[6..14].try_into().unwrap()),
        captured_delta_us: u32_at(14),
        encode_start_delta_us: u32_at(18),
        encode_end_delta_us: u32_at(22),
    };
    let mut rest = &payload[FrameMeta::LEN..];
    let mut param_sets = Vec::with_capacity(ps_count);
    for _ in 0..ps_count {
        if rest.len() < 2 {
            return Err(WireError::Truncated);
        }
        let len = u16::from_le_bytes(rest[..2].try_into().unwrap()) as usize;
        rest = &rest[2..];
        if len == 0 || rest.len() < len {
            return Err(WireError::Invalid("parameter set length"));
        }
        param_sets.push(&rest[..len]);
        rest = &rest[len..];
    }
    if rest.is_empty() {
        return Err(WireError::Invalid("empty access unit"));
    }
    Ok(ParsedFrame { meta, param_sets, data: rest })
}

/// Header of an audio datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub codec: u8,
    pub seq: u32,
    /// Capture time of the first sample, on the sender's clock.
    pub capture_us: u64,
}

impl AudioHeader {
    pub const LEN: usize = 14;

    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(KIND_AUDIO);
        out.push(self.codec);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.capture_us.to_le_bytes());
    }

    pub fn parse(dgram: &[u8]) -> Result<(Self, &[u8]), WireError> {
        if dgram.len() < Self::LEN {
            return Err(WireError::Truncated);
        }
        if dgram[0] != KIND_AUDIO {
            return Err(WireError::UnknownKind(dgram[0]));
        }
        Ok((
            AudioHeader {
                codec: dgram[1],
                seq: u32::from_le_bytes(dgram[2..6].try_into().unwrap()),
                capture_us: u64::from_le_bytes(dgram[6..14].try_into().unwrap()),
            },
            &dgram[Self::LEN..],
        ))
    }
}

/// Peeks at a datagram's kind byte.
pub fn datagram_kind(dgram: &[u8]) -> Option<u8> {
    dgram.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> FrameMeta {
        FrameMeta {
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            display_us: 123_456_789_012,
            captured_delta_us: 900,
            encode_start_delta_us: 1_000,
            encode_end_delta_us: 4_200,
        }
    }

    #[test]
    fn frame_prefix_roundtrip() {
        let sps = [0x67u8, 1, 2, 3];
        let pps = [0x68u8, 9];
        let au = [0, 0, 0, 2, 0x65, 0x88];
        let mut payload = Vec::new();
        write_frame_prefix(&meta(), &[&sps, &pps], &mut payload);
        assert_eq!(payload.len(), FrameMeta::LEN + 2 + 4 + 2 + 2);
        payload.extend_from_slice(&au);

        let parsed = parse_frame(&payload).unwrap();
        assert_eq!(parsed.meta, meta());
        assert_eq!(parsed.param_sets, vec![&sps[..], &pps[..]]);
        assert_eq!(parsed.data, &au);
        assert_eq!(parsed.meta.encode_end_us(), 123_456_789_012 + 4_200);
    }

    #[test]
    fn parse_frame_rejects_truncation() {
        let mut payload = Vec::new();
        write_frame_prefix(&meta(), &[&[1, 2, 3]], &mut payload);
        payload.push(0xAA);
        for cut in 0..payload.len() {
            assert!(parse_frame(&payload[..cut]).is_err(), "cut at {cut} should fail");
        }
        assert!(parse_frame(&payload).is_ok());
    }

    #[test]
    fn fragmenting_splits_across_parts() {
        let a: Vec<u8> = (0..100u8).collect();
        let b: Vec<u8> = (100..250u8).collect();
        let mut dgrams = Vec::new();
        let n = fragment_frame(7, true, &[&a, &b], FragHeader::LEN + 64, |d| {
            dgrams.push(d);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(n, 4); // 250 bytes / 64
        assert_eq!(dgrams.len(), 4);

        let mut joined = Vec::new();
        for (i, d) in dgrams.iter().enumerate() {
            assert!(d.len() <= FragHeader::LEN + 64);
            let (h, payload) = FragHeader::parse(d).unwrap();
            assert_eq!(h.frame_id, 7);
            assert!(h.is_keyframe());
            assert_eq!(h.frag_index as usize, i);
            assert_eq!(h.frag_count, 4);
            assert_eq!(h.frag_size, 64);
            joined.extend_from_slice(payload);
        }
        let expect: Vec<u8> = (0..250u8).collect();
        assert_eq!(joined, expect);
    }

    #[test]
    fn fragmenting_stops_when_the_sink_says_so() {
        let body = vec![9u8; 1_000];
        let mut built = 0;
        let n = fragment_frame(3, false, &[&body], FragHeader::LEN + 100, |_| {
            built += 1;
            if built == 2 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        });
        assert_eq!(n, Some(10), "still reports how many fragments the frame has");
        assert_eq!(built, 2, "but builds none after the sink breaks");
    }

    #[test]
    fn fragment_header_validation() {
        let mut d = vec![0u8; FragHeader::LEN + 4];
        FragHeader { flags: 0, frame_id: 1, frag_index: 0, frag_count: 2, frag_size: 4 }.write(&mut d);
        assert!(FragHeader::parse(&d).is_ok());
        // index >= count
        FragHeader { flags: 0, frame_id: 1, frag_index: 2, frag_count: 2, frag_size: 4 }.write(&mut d);
        assert!(FragHeader::parse(&d).is_err());
        // non-final fragment shorter than frag_size
        FragHeader { flags: 0, frame_id: 1, frag_index: 0, frag_count: 2, frag_size: 8 }.write(&mut d);
        assert!(FragHeader::parse(&d).is_err());
        // payload longer than frag_size
        FragHeader { flags: 0, frame_id: 1, frag_index: 1, frag_count: 2, frag_size: 2 }.write(&mut d);
        assert!(FragHeader::parse(&d).is_err());
        // unknown flag bits
        FragHeader { flags: 0x82, frame_id: 1, frag_index: 0, frag_count: 2, frag_size: 4 }.write(&mut d);
        assert_eq!(FragHeader::parse(&d), Err(WireError::Invalid("unknown flags")));
        assert_eq!(FragHeader::parse(&d[..5]), Err(WireError::Truncated));
        d[0] = 9;
        assert_eq!(FragHeader::parse(&d), Err(WireError::UnknownKind(9)));
    }

    #[test]
    fn sender_and_receiver_agree_on_the_size_limit() {
        // The largest frame the sender will fragment must be accepted by the
        // receiver, including its final (short) fragment.
        let frag_size = 1_200usize;
        let big = vec![0u8; MAX_FRAME_BYTES];
        let mut first = None;
        let mut last = None;
        let n = fragment_frame(1, false, &[&big], FragHeader::LEN + frag_size, |d| {
            if first.is_none() {
                first = Some(d.clone());
            }
            last = Some(d);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(n, MAX_FRAME_BYTES.div_ceil(frag_size));
        assert!(FragHeader::parse(&first.unwrap()).is_ok());
        assert!(FragHeader::parse(&last.unwrap()).is_ok());
        // One byte more is refused by the sender...
        let too_big = vec![0u8; MAX_FRAME_BYTES + 1];
        assert_eq!(fragment_frame(1, false, &[&too_big], FragHeader::LEN + frag_size, |_| ControlFlow::Continue(())), None);
        // ...and a header describing a larger frame is refused by the receiver.
        let mut d = vec![0u8; FragHeader::LEN + frag_size];
        let count = (MAX_FRAME_BYTES / frag_size + 2) as u16;
        FragHeader { flags: 0, frame_id: 1, frag_index: 0, frag_count: count, frag_size: frag_size as u16 }.write(&mut d);
        assert_eq!(FragHeader::parse(&d), Err(WireError::Invalid("frame too large")));
    }

    #[test]
    fn hostile_timestamps_do_not_overflow() {
        let m = FrameMeta { display_us: u64::MAX - 5, encode_end_delta_us: u32::MAX, ..meta() };
        assert_eq!(m.encode_end_us(), u64::MAX);
        assert_eq!(m.captured_us(), u64::MAX);
        assert_eq!(FrameMeta::delta(100, 50), 0);
        assert_eq!(FrameMeta::delta(0, u64::MAX), u32::MAX);
    }

    #[test]
    fn audio_header_roundtrip() {
        let mut d = Vec::new();
        AudioHeader { codec: 0, seq: 42, capture_us: 99 }.write(&mut d);
        assert_eq!(d.len(), AudioHeader::LEN);
        d.extend_from_slice(&[1, 2, 3]);
        let (h, p) = AudioHeader::parse(&d).unwrap();
        assert_eq!((h.seq, h.capture_us, h.codec), (42, 99, 0));
        assert_eq!(p, &[1, 2, 3]);
    }
}

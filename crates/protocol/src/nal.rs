//! Just enough H.264 / HEVC bitstream inspection to answer one question: can a
//! decoder start from this access unit?
//!
//! The receiver's recovery logic hinges on that. A frame that merely *claims*
//! to be a keyframe — or that carries valid parameter sets in front of an
//! ordinary dependent picture — must not be allowed to mark the reference chain
//! healthy, because the decoder would then silently produce garbage.
//!
//! Access units are in AVCC form: each NAL unit preceded by its 4-byte
//! big-endian length. Parameter sets travel separately, as bare NAL units.

use crate::msg::Codec;

/// Iterates the NAL units of an AVCC buffer. Yields `Err(())` once, then stops,
/// if the framing is malformed (short length field, zero or overlong length).
pub fn avcc_nals(mut data: &[u8]) -> impl Iterator<Item = Result<&[u8], ()>> {
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed || data.is_empty() {
            return None;
        }
        if data.len() < 4 {
            failed = true;
            return Some(Err(()));
        }
        let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if len == 0 || len > data.len() - 4 {
            failed = true;
            return Some(Err(()));
        }
        let (nal, rest) = data[4..].split_at(len);
        data = rest;
        Some(Ok(nal))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A coded slice of a picture any decoder can start from (IDR / IRAP).
    RandomAccessSlice,
    /// A coded slice that depends on previously decoded pictures.
    DependentSlice,
    ParameterSet,
    /// SEI, access unit delimiters, filler: harmless anywhere.
    Other,
}

/// Classifies a NAL unit, or `None` if it is not acceptable for `codec`.
///
/// This is deliberately an allow-list. A NAL is rejected if its header breaks a
/// mandatory rule of the codec, if it is a type this pipeline never produces
/// (data partitioning, scalable/multiview slice extensions, reserved types), or
/// if a slice or parameter set consists of nothing but its header.
fn classify(codec: Codec, nal: &[u8]) -> Option<Kind> {
    match codec {
        Codec::H264 => {
            let header = *nal.first()?;
            if header & 0x80 != 0 {
                return None; // forbidden_zero_bit
            }
            let ref_idc = (header >> 5) & 0x03;
            let has_payload = nal.len() > 1;
            match header & 0x1F {
                // IDR slice. nal_ref_idc must be non-zero for an IDR picture.
                5 if ref_idc != 0 && has_payload => Some(Kind::RandomAccessSlice),
                // Non-IDR slice.
                1 if has_payload => Some(Kind::DependentSlice),
                // SPS: profile_idc, constraint flags and level_idc at minimum.
                7 if ref_idc != 0 && nal.len() >= 4 => Some(Kind::ParameterSet),
                // PPS, SPS extension, subset SPS.
                8 if ref_idc != 0 && has_payload => Some(Kind::ParameterSet),
                13 | 15 if has_payload => Some(Kind::ParameterSet),
                // SEI, access unit delimiter, end of sequence/stream, filler.
                6 | 9 | 10 | 11 | 12 => Some(Kind::Other),
                // Everything else: header-only slices/sets, data partitions
                // (2-4), slice extensions (14, 20, 21), auxiliary slices (19),
                // reserved and unspecified types.
                _ => None,
            }
        }
        Codec::Hevc => {
            if nal.len() < 2 || nal[0] & 0x80 != 0 {
                return None;
            }
            // nuh_temporal_id_plus1 is never zero in a valid NAL header.
            let temporal_id_plus1 = nal[1] & 0x07;
            if temporal_id_plus1 == 0 {
                return None;
            }
            let has_payload = nal.len() > 2;
            match (nal[0] >> 1) & 0x3F {
                // IRAP pictures (BLA, IDR, CRA) are always in temporal layer 0.
                16..=21 if temporal_id_plus1 == 1 && has_payload => Some(Kind::RandomAccessSlice),
                // Trailing and leading pictures.
                0..=9 if has_payload => Some(Kind::DependentSlice),
                // VPS and SPS are always in temporal layer 0.
                32 | 33 if temporal_id_plus1 == 1 && has_payload => Some(Kind::ParameterSet),
                34 if has_payload => Some(Kind::ParameterSet), // PPS
                // AUD, end of sequence/bitstream, filler, prefix/suffix SEI.
                35..=40 => Some(Kind::Other),
                // Header-only slices/sets, reserved and unspecified types.
                _ => None,
            }
        }
    }
}

/// The parameter-set NAL types a decoder needs, in the order the encoder emits them.
fn required_parameter_sets(codec: Codec) -> &'static [u8] {
    match codec {
        Codec::H264 => &[7, 8],       // SPS, PPS
        Codec::Hevc => &[32, 33, 34], // VPS, SPS, PPS
    }
}

fn nal_type(codec: Codec, nal: &[u8]) -> Option<u8> {
    classify(codec, nal)?;
    Some(match codec {
        Codec::H264 => nal[0] & 0x1F,
        Codec::Hevc => (nal[0] >> 1) & 0x3F,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Well-formed, and every slice is a random-access slice: decoding can start here.
    Keyframe,
    /// Well-formed, with at least one slice that references earlier pictures.
    Dependent,
    /// Not something to hand to a decoder.
    Malformed,
}

/// Inspects an access unit. `param_sets` are the sets that arrived with it.
///
/// `Keyframe` additionally requires that `param_sets` contains every parameter
/// set type the codec needs, with correct NAL types — so the frame is enough to
/// (re)start a decoder with no prior state.
pub fn inspect(codec: Codec, param_sets: &[&[u8]], access_unit: &[u8]) -> Verdict {
    let mut random_access = 0usize;
    let mut dependent = 0usize;
    for nal in avcc_nals(access_unit) {
        let Ok(nal) = nal else {
            return Verdict::Malformed;
        };
        match classify(codec, nal) {
            Some(Kind::RandomAccessSlice) => random_access += 1,
            Some(Kind::DependentSlice) => dependent += 1,
            Some(Kind::ParameterSet | Kind::Other) => {}
            None => return Verdict::Malformed,
        }
    }
    if random_access + dependent == 0 {
        return Verdict::Malformed; // no picture data at all
    }
    if dependent > 0 {
        return Verdict::Dependent;
    }

    // Every slice is random-access. It is only a usable keyframe if the
    // parameter sets really are the right kinds of NAL unit.
    let mut types = Vec::with_capacity(param_sets.len());
    for ps in param_sets {
        match nal_type(codec, ps) {
            Some(t) if classify(codec, ps) == Some(Kind::ParameterSet) => types.push(t),
            _ => return Verdict::Malformed,
        }
    }
    if required_parameter_sets(codec).iter().all(|t| types.contains(t)) {
        Verdict::Keyframe
    } else {
        // An IDR picture without its parameter sets cannot start a decoder,
        // but nothing depends on earlier pictures either; a decoder that
        // already has matching sets could use it. Treat it as dependent (on
        // decoder state) so it never heals a broken chain.
        Verdict::Dependent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avcc(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
            out.extend_from_slice(n);
        }
        out
    }

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c];
    const IDR: &[u8] = &[0x65, 0x88, 0x80];
    const P: &[u8] = &[0x41, 0x9a, 0x02];
    const SEI: &[u8] = &[0x06, 0x05, 0x01];

    // HEVC NAL headers are two bytes: type in bits 1-6 of the first.
    const H_VPS: &[u8] = &[32 << 1, 1, 0x0c];
    const H_SPS: &[u8] = &[33 << 1, 1, 0x01];
    const H_PPS: &[u8] = &[34 << 1, 1, 0xc1];
    const H_IDR: &[u8] = &[19 << 1, 1, 0xaf];
    const H_CRA: &[u8] = &[21 << 1, 1, 0xaf];
    const H_TRAIL: &[u8] = &[1 << 1, 1, 0xd0];

    #[test]
    fn avcc_iteration() {
        let buf = avcc(&[IDR, SEI]);
        let nals: Vec<_> = avcc_nals(&buf).collect();
        assert_eq!(nals, vec![Ok(IDR), Ok(SEI)]);
        assert_eq!(avcc_nals(&[]).count(), 0);
        // Malformed framing yields one error and then stops.
        assert_eq!(avcc_nals(&[0, 0, 0, 9, 1]).collect::<Vec<_>>(), vec![Err(())]);
        assert_eq!(avcc_nals(&[0, 0, 0]).collect::<Vec<_>>(), vec![Err(())]);
        assert_eq!(avcc_nals(&[0, 0, 0, 0, 1]).collect::<Vec<_>>(), vec![Err(())]);
        let mut trailing = avcc(&[IDR]);
        trailing.push(7);
        assert_eq!(avcc_nals(&trailing).collect::<Vec<_>>(), vec![Ok(IDR), Err(())]);
    }

    #[test]
    fn h264_keyframes() {
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[IDR])), Verdict::Keyframe);
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[SEI, IDR, IDR])), Verdict::Keyframe, "SEI and multi-slice");
        assert_eq!(inspect(Codec::H264, &[PPS, SPS], &avcc(&[IDR])), Verdict::Keyframe, "order of sets is irrelevant");
    }

    /// The case that matters: genuine parameter sets in front of a P-frame.
    #[test]
    fn valid_parameter_sets_do_not_make_a_dependent_picture_a_keyframe() {
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[P])), Verdict::Dependent);
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[IDR, P])), Verdict::Dependent, "mixed slices");
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[H_TRAIL])), Verdict::Dependent);
        assert_eq!(inspect(Codec::H264, &[], &avcc(&[P])), Verdict::Dependent, "an ordinary P-frame");
    }

    #[test]
    fn parameter_sets_must_be_the_right_nal_types() {
        // Two non-empty byte strings are not an SPS and a PPS.
        assert_eq!(inspect(Codec::H264, &[&[1, 2, 3], &[4, 5]], &avcc(&[IDR])), Verdict::Malformed);
        assert_eq!(inspect(Codec::H264, &[SPS, SPS], &avcc(&[IDR])), Verdict::Dependent, "no PPS");
        assert_eq!(inspect(Codec::H264, &[SPS], &avcc(&[IDR])), Verdict::Dependent);
        assert_eq!(inspect(Codec::H264, &[], &avcc(&[IDR])), Verdict::Dependent, "IDR without sets cannot start a decoder");
        assert_eq!(inspect(Codec::H264, &[SPS, IDR], &avcc(&[IDR])), Verdict::Malformed, "a slice is not a parameter set");
        assert_eq!(inspect(Codec::H264, &[SPS, &[]], &avcc(&[IDR])), Verdict::Malformed);
        // HEVC sets presented to the H.264 rules (and vice versa) do not pass.
        assert_ne!(inspect(Codec::H264, &[H_VPS, H_SPS, H_PPS], &avcc(&[IDR])), Verdict::Keyframe);
        assert_ne!(inspect(Codec::Hevc, &[SPS, PPS], &avcc(&[H_IDR])), Verdict::Keyframe);
    }

    /// A NAL that is only a header is not a picture or a parameter set, however
    /// correct its type bits and framing are.
    #[test]
    fn header_only_nals_are_not_accepted() {
        // The exact case from review: one-byte SPS, PPS and IDR.
        assert_eq!(inspect(Codec::H264, &[&[0x67], &[0x68]], &[0, 0, 0, 1, 0x65]), Verdict::Malformed);
        // Genuine parameter sets do not rescue a payloadless IDR...
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[&[0x65]])), Verdict::Malformed);
        // ...and a real IDR is not a keyframe with payloadless or truncated sets.
        assert_eq!(inspect(Codec::H264, &[&[0x67], PPS], &avcc(&[IDR])), Verdict::Malformed);
        assert_eq!(inspect(Codec::H264, &[&[0x67, 0x64, 0x00], PPS], &avcc(&[IDR])), Verdict::Malformed, "SPS too short");
        assert_eq!(inspect(Codec::H264, &[SPS, &[0x68]], &avcc(&[IDR])), Verdict::Malformed);
        assert_eq!(inspect(Codec::H264, &[], &avcc(&[&[0x41]])), Verdict::Malformed, "payloadless P slice");
        // HEVC: two header bytes and nothing else.
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[&[19 << 1, 1]])), Verdict::Malformed);
        assert_eq!(inspect(Codec::Hevc, &[&[32 << 1, 1], H_SPS, H_PPS], &avcc(&[H_IDR])), Verdict::Malformed);
    }

    #[test]
    fn mandatory_header_rules_are_enforced() {
        // H.264: an IDR slice, SPS or PPS with nal_ref_idc == 0 is invalid.
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[&[0x05, 0x88, 0x80]])), Verdict::Malformed);
        assert_eq!(inspect(Codec::H264, &[&[0x07, 0x64, 0x00, 0x1f], PPS], &avcc(&[IDR])), Verdict::Malformed);
        assert_eq!(inspect(Codec::H264, &[SPS, &[0x08, 0xee]], &avcc(&[IDR])), Verdict::Malformed);
        // HEVC: nuh_temporal_id_plus1 == 0 is forbidden everywhere.
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[&[19 << 1, 0, 0xaf]])), Verdict::Malformed);
        assert_eq!(inspect(Codec::Hevc, &[&[32 << 1, 0, 0x0c], H_SPS, H_PPS], &avcc(&[H_IDR])), Verdict::Malformed);
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[1 << 1, 0, 0xd0]])), Verdict::Malformed);
        // HEVC: an IRAP picture (or VPS/SPS) outside temporal layer 0 is invalid.
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[&[19 << 1, 2, 0xaf]])), Verdict::Malformed);
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, &[33 << 1, 3, 0x01], H_PPS], &avcc(&[H_IDR])), Verdict::Malformed);
        // A trailing picture in a higher temporal layer is fine.
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[1 << 1, 2, 0xd0]])), Verdict::Dependent);
    }

    /// Slice types this pipeline never produces are rejected, not waved
    /// through as harmless non-picture NALs.
    #[test]
    fn unsupported_slice_types_are_rejected() {
        for unsupported in [2u8, 3, 4, 14, 19, 20, 21, 0, 16, 24, 31] {
            let nal = [0x60 | unsupported, 0x88, 0x80];
            assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[IDR, &nal])), Verdict::Malformed, "H.264 type {unsupported}");
        }
        for unsupported in [10u8, 15, 22, 23, 24, 31, 41, 47, 48, 63] {
            let nal = [unsupported << 1, 1, 0xaf];
            assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[H_IDR, &nal])), Verdict::Malformed, "HEVC type {unsupported}");
        }
        // The genuinely harmless ones still pass.
        let aud: &[u8] = &[0x09, 0xf0];
        let filler: &[u8] = &[0x0c, 0xff];
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[aud, SEI, IDR, filler])), Verdict::Keyframe);
        let h_sei: &[u8] = &[39 << 1, 1, 0x01];
        let h_aud: &[u8] = &[35 << 1, 1, 0x50];
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[h_aud, h_sei, H_IDR])), Verdict::Keyframe);
    }

    #[test]
    fn hevc_keyframes() {
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[H_IDR])), Verdict::Keyframe);
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[H_CRA])), Verdict::Keyframe);
        assert_eq!(inspect(Codec::Hevc, &[H_SPS, H_PPS], &avcc(&[H_IDR])), Verdict::Dependent, "VPS missing");
        assert_eq!(inspect(Codec::Hevc, &[H_VPS, H_SPS, H_PPS], &avcc(&[H_IDR, H_TRAIL])), Verdict::Dependent);
    }

    #[test]
    fn malformed_access_units() {
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &[]), Verdict::Malformed, "empty");
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &[0, 0, 0, 9, 0x65]), Verdict::Malformed, "length overruns");
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[SEI])), Verdict::Malformed, "no picture data");
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[&[0xE5, 1, 2]])), Verdict::Malformed, "forbidden bit set");
        assert_eq!(inspect(Codec::H264, &[], &[0xFF; 40]), Verdict::Malformed, "garbage");
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[19 << 1]])), Verdict::Malformed, "one-byte HEVC NAL");
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[12 << 1, 1, 0xaf]])), Verdict::Malformed, "reserved VCL type");
    }
}

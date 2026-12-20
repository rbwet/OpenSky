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

/// Classifies a NAL unit, or `None` if its header is invalid for `codec`.
fn classify(codec: Codec, nal: &[u8]) -> Option<Kind> {
    match codec {
        Codec::H264 => {
            let header = *nal.first()?;
            if header & 0x80 != 0 {
                return None; // forbidden_zero_bit
            }
            Some(match header & 0x1F {
                5 => Kind::RandomAccessSlice,  // IDR
                1..=4 => Kind::DependentSlice, // non-IDR slice / data partitions
                7 | 8 | 13 | 15 => Kind::ParameterSet,
                0 => return None,
                _ => Kind::Other,
            })
        }
        Codec::Hevc => {
            if nal.len() < 2 || nal[0] & 0x80 != 0 {
                return None;
            }
            Some(match (nal[0] >> 1) & 0x3F {
                16..=21 => Kind::RandomAccessSlice, // BLA, IDR, CRA
                0..=9 => Kind::DependentSlice,      // trailing / leading pictures
                32..=34 => Kind::ParameterSet,      // VPS, SPS, PPS
                10..=15 | 22..=31 => return None,   // reserved VCL types
                _ => Kind::Other,
            })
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
        assert_eq!(inspect(Codec::H264, &[SPS, PPS], &avcc(&[&[0xE5, 1]])), Verdict::Malformed, "forbidden bit set");
        assert_eq!(inspect(Codec::H264, &[], &[0xFF; 40]), Verdict::Malformed, "garbage");
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[19 << 1]])), Verdict::Malformed, "one-byte HEVC NAL");
        assert_eq!(inspect(Codec::Hevc, &[], &avcc(&[&[12 << 1, 1]])), Verdict::Malformed, "reserved VCL type");
    }
}

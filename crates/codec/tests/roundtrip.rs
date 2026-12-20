//! Encodes synthetic desktop-like frames with the hardware encoder and decodes
//! them again, checking frame identity via the pattern's embedded barcode.
#![cfg(target_os = "macos")]

use opensky_capture::pattern;
use opensky_codec::{Codec, DecodeError, Decoder, EncodedFrame, Encoder, EncoderConfig, FrameTimes, RateControl};
use opensky_mac::cv::{kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as NV12, PixelBufferPool};
use opensky_protocol::clock::now_us;
use std::sync::{Arc, Mutex};

const W: usize = 1280;
const H: usize = 720;

struct Owned {
    keyframe: bool,
    param_sets: Vec<Vec<u8>>,
    data: Vec<u8>,
    encode_us: u64,
    width: u32,
    height: u32,
}

fn config(codec: Codec, rate_control: RateControl, bitrate_bps: u32) -> EncoderConfig {
    EncoderConfig { codec, width: W as u32, height: H as u32, fps: 60, bitrate_bps, keyframe_interval_s: None, rate_control }
}

fn encode_frames(cfg: EncoderConfig, n: u32, force_at: &[u32]) -> Vec<Owned> {
    let out: Arc<Mutex<Vec<Owned>>> = Arc::default();
    let sink = out.clone();
    let enc = Encoder::new(cfg.clone(), move |f: EncodedFrame<'_>| {
        sink.lock().unwrap().push(Owned {
            keyframe: f.keyframe,
            param_sets: f.param_sets.iter().map(|p| p.to_vec()).collect(),
            data: f.data.to_vec(),
            encode_us: f.encode_end_us - f.times.encode_start_us,
            width: f.width,
            height: f.height,
        });
    })
    .expect("create encoder");
    assert_eq!(enc.is_hardware(), Some(true), "tests expect the hardware encoder");
    assert_eq!(enc.low_latency_rate_control(), cfg.rate_control == RateControl::LowLatency);

    let pool = PixelBufferPool::new(W, H, NV12).expect("pool");
    for i in 0..n {
        let pb = pool.get().expect("buffer");
        pb.tag_bt709();
        pattern::draw(&pb, i);
        let t = now_us();
        let times = FrameTimes { display_us: t, captured_us: t, encode_start_us: 0 };
        enc.encode(&pb, times, i == 0 || force_at.contains(&i)).expect("encode");
        // Pace like a real 60 fps source so rate control behaves normally.
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    enc.flush();
    assert_eq!(enc.failures().0, 0, "encoder failures: {:?}", enc.failures());
    assert_eq!(enc.frames_dropped(), 0, "easy content at 8 Mbps must not be dropped");
    drop(enc);
    let frames = std::mem::take(&mut *out.lock().unwrap());
    frames
}

fn roundtrip(codec: Codec, rate_control: RateControl) {
    let n = 40u32;
    let frames = encode_frames(config(codec, rate_control, 8_000_000), n, &[20]);
    assert_eq!(frames.len(), n as usize, "one access unit out per frame in (no encoder-side delay)");

    assert!(frames[0].keyframe, "first frame is a keyframe");
    let min_sets = if codec == Codec::H264 { 2 } else { 3 };
    assert!(frames[0].param_sets.len() >= min_sets, "{} parameter sets", frames[0].param_sets.len());
    assert!(frames[20].keyframe, "forced keyframe honoured");
    for (i, f) in frames.iter().enumerate() {
        assert_eq!((f.width, f.height), (W as u32, H as u32));
        if !matches!(i, 0 | 20) {
            assert!(!f.keyframe, "frame {i} should be a P-frame (infinite GOP)");
            assert!(f.param_sets.is_empty());
        }
    }
    assert!(frames[0].data.len() > 4 * frames[5].data.len(), "keyframes dwarf P-frames");

    let mut dec = Decoder::new();
    let mut decode_us = Vec::new();
    for (i, f) in frames.iter().enumerate() {
        let ps: Vec<&[u8]> = f.param_sets.iter().map(|p| p.as_slice()).collect();
        let t0 = now_us();
        let pb = dec.decode(codec, &ps, &f.data).expect("decode").expect("a frame out for every frame in");
        decode_us.push(now_us() - t0);
        assert_eq!((pb.width(), pb.height()), (W, H));
        assert_eq!(pb.pixel_format(), NV12);
        assert!(!pb.io_surface().is_null(), "decoded frames are IOSurface-backed (zero-copy presentable)");
        // Frame i in must be frame i out: proves there is no reordering or
        // pipeline delay anywhere in encode or decode.
        assert_eq!(pattern::read_index(&pb), Some(i as u32), "decoded frame {i} carries the wrong picture");
    }
    assert_eq!(dec.is_hardware(), Some(true));

    let enc_us: Vec<u64> = frames.iter().skip(2).map(|f| f.encode_us).collect();
    let avg = |v: &[u64]| v.iter().sum::<u64>() as f64 / v.len() as f64 / 1000.0;
    let max = |v: &[u64]| *v.iter().max().unwrap() as f64 / 1000.0;
    let p_bytes = frames.iter().filter(|f| !f.keyframe).map(|f| f.data.len()).sum::<usize>() / (n as usize - 2);
    eprintln!(
        "{codec:?}/{rate_control:?} {W}x{H}: encode avg {:.2} ms (max {:.2}), decode avg {:.2} ms (max {:.2}), keyframe {} B, P-frame avg {} B",
        avg(&enc_us),
        max(&enc_us),
        avg(&decode_us[2..]),
        max(&decode_us[2..]),
        frames[0].data.len(),
        p_bytes,
    );
    assert!(max(&enc_us) < 40.0, "hardware encode should take a few ms, not {:.1}", max(&enc_us));
}

#[test]
fn h264_low_latency_roundtrip() {
    roundtrip(Codec::H264, RateControl::LowLatency);
}

#[test]
fn h264_classic_roundtrip() {
    roundtrip(Codec::H264, RateControl::Classic);
}

#[test]
fn hevc_low_latency_roundtrip() {
    roundtrip(Codec::Hevc, RateControl::LowLatency);
}

#[test]
fn hevc_classic_roundtrip() {
    roundtrip(Codec::Hevc, RateControl::Classic);
}

#[test]
fn decoder_demands_a_keyframe_and_recovers() {
    let frames = encode_frames(config(Codec::H264, RateControl::LowLatency, 4_000_000), 4, &[]);
    let mut dec = Decoder::new();
    assert!(matches!(dec.decode(Codec::H264, &[], &frames[1].data), Err(DecodeError::NeedKeyframe)));
    // Garbage is rejected up front rather than handed to the hardware.
    assert!(matches!(dec.decode(Codec::H264, &[], &[1, 2, 3]), Err(DecodeError::Malformed)));
    assert!(matches!(dec.decode(Codec::H264, &[], &[0, 0, 0, 9, 1, 2]), Err(DecodeError::Malformed)));
    // Recovers once a keyframe arrives.
    let ps: Vec<&[u8]> = frames[0].param_sets.iter().map(|p| p.as_slice()).collect();
    let pb = dec.decode(Codec::H264, &ps, &frames[0].data).unwrap().unwrap();
    assert_eq!(pattern::read_index(&pb), Some(0));
    let pb = dec.decode(Codec::H264, &[], &frames[1].data).unwrap().unwrap();
    assert_eq!(pattern::read_index(&pb), Some(1));
    // A frame claiming the wrong codec does not reach the H.264 session.
    assert!(matches!(dec.decode(Codec::Hevc, &[], &frames[2].data), Err(DecodeError::NeedKeyframe)));
    // Bogus parameter sets are an error, and the decoder is still usable after.
    assert!(dec.decode(Codec::H264, &[&[0x67, 0xff], &[0x68]], &frames[0].data).is_err());
    let pb = dec.decode(Codec::H264, &ps, &frames[0].data).unwrap().unwrap();
    assert_eq!(pattern::read_index(&pb), Some(0));
}

#[test]
fn encoder_rejects_bad_config() {
    let mut cfg = config(Codec::H264, RateControl::LowLatency, 1_000_000);
    cfg.width = 1281;
    assert!(Encoder::new(cfg, |_| {}).is_err(), "odd width");
    let mut cfg = config(Codec::H264, RateControl::LowLatency, 1_000_000);
    cfg.fps = 0;
    assert!(Encoder::new(cfg, |_| {}).is_err(), "zero fps");
}

/// Bytes produced for one second of a hard-to-code source at the given target.
fn bytes_at(rate_control: RateControl, bitrate: u32) -> usize {
    let out: Arc<Mutex<usize>> = Arc::default();
    let sink = out.clone();
    // Start high, then retarget: exercises set_bitrate on a live session.
    let enc = Encoder::new(config(Codec::H264, rate_control, 20_000_000), move |f: EncodedFrame<'_>| {
        if !f.keyframe {
            *sink.lock().unwrap() += f.data.len();
        }
    })
    .unwrap();
    enc.set_bitrate(bitrate);
    let pool = PixelBufferPool::new(W, H, NV12).unwrap();
    let mut seed = 0x1234_5678u32;
    for i in 0..60u32 {
        let pb = pool.get().unwrap();
        pattern::draw(&pb, i);
        // Fresh noise over a quarter of the picture every frame: far more
        // detail than the low target can carry, so rate control must act.
        pb.with_planes_mut(|planes| {
            let y = &mut planes[0];
            for row in y.height / 4..y.height * 3 / 4 {
                for b in &mut y.data[row * y.stride + y.width / 4..row * y.stride + y.width * 3 / 4] {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *b = 16 + ((seed >> 24) % 200) as u8;
                }
            }
        })
        .unwrap();
        let t = now_us();
        enc.encode(&pb, FrameTimes { display_us: t, captured_us: t, encode_start_us: 0 }, i == 0).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    enc.flush();
    let n = *out.lock().unwrap();
    n
}

#[test]
fn bitrate_changes_take_effect() {
    for rc in [RateControl::LowLatency, RateControl::Classic] {
        let low = bytes_at(rc, 1_500_000);
        let high = bytes_at(rc, 12_000_000);
        eprintln!("{rc:?}: 1 s of noisy 720p -> {low} B at 1.5 Mbps target, {high} B at 12 Mbps target");
        assert!(high > low * 2, "{rc:?}: raising the bitrate should produce much more data ({low} vs {high})");
        // 1.5 Mbps is 187 kB/s. Allow 2x for settling after the retarget.
        assert!(low < 375_000, "{rc:?}: 1.5 Mbps target produced {low} bytes in one second");
    }
}

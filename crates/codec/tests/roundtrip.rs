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
    emitted_us: u64,
    width: u32,
    height: u32,
}

fn config(codec: Codec, rate_control: RateControl, bitrate_bps: u32) -> EncoderConfig {
    EncoderConfig {
        codec,
        width: W as u32,
        height: H as u32,
        fps: 60,
        bitrate_bps,
        max_bitrate_bps: bitrate_bps.max(20_000_000),
        keyframe_interval_s: None,
        rate_control,
    }
}

fn collecting_encoder(cfg: EncoderConfig) -> (Encoder, Arc<Mutex<Vec<Owned>>>) {
    let out: Arc<Mutex<Vec<Owned>>> = Arc::default();
    let sink = out.clone();
    let rc = cfg.rate_control;
    let enc = Encoder::new(cfg, move |f: EncodedFrame<'_>| {
        sink.lock().unwrap().push(Owned {
            keyframe: f.keyframe,
            param_sets: f.param_sets.iter().map(|p| p.to_vec()).collect(),
            data: f.data.to_vec(),
            encode_us: f.encode_end_us - f.times.encode_start_us,
            emitted_us: f.encode_end_us,
            width: f.width,
            height: f.height,
        });
    })
    .expect("create encoder");
    assert_eq!(enc.is_hardware(), Some(true), "tests expect the hardware encoder");
    assert_eq!(enc.low_latency_rate_control(), rc == RateControl::LowLatency);
    (enc, out)
}

fn pattern_frame(pool: &PixelBufferPool, index: u32) -> opensky_mac::PixelBuffer {
    let mut pb = pool.get().expect("buffer");
    pb.tag_bt709();
    pattern::draw(&mut pb, index);
    pb.freeze()
}

fn submit(enc: &Encoder, pb: &opensky_mac::PixelBuffer, force: bool) -> u64 {
    let t = now_us();
    let times = FrameTimes { display_us: t, captured_us: t, ..Default::default() };
    enc.encode(pb, times, force).expect("encode");
    now_us() - t
}

/// Encodes `n` pattern frames at 60 fps. Returns the frames and how long each
/// `encode()` call took.
fn encode_frames(cfg: EncoderConfig, n: u32, force_at: &[u32]) -> (Vec<Owned>, Vec<u64>) {
    let (enc, out) = collecting_encoder(cfg);
    let pool = PixelBufferPool::new(W, H, NV12).expect("pool");
    let mut submit_us = Vec::new();
    for i in 0..n {
        let pb = pattern_frame(&pool, i);
        submit_us.push(submit(&enc, &pb, i == 0 || force_at.contains(&i)));
        // Pace like a real 60 fps source so rate control behaves normally.
        std::thread::sleep(std::time::Duration::from_millis(16));
        // The proof that the encoder holds nothing back: frame i has already
        // been emitted before frame i+1 is submitted, with no flush involved.
        // (A pipeline with even one frame of internal delay fails this.)
        assert_eq!(out.lock().unwrap().len(), i as usize + 1, "frame {i} was not emitted within one frame interval");
    }
    assert_eq!(enc.failures().0, 0, "encoder failures: {:?}", enc.failures());
    assert_eq!(enc.frames_dropped(), 0, "easy content at 8 Mbps must not be dropped");
    assert_eq!(enc.frames_suppressed(), 0);
    assert!(!enc.chain_broken());
    drop(enc);
    let frames = std::mem::take(&mut *out.lock().unwrap());
    (frames, submit_us)
}

fn roundtrip(codec: Codec, rate_control: RateControl) {
    let n = 40u32;
    let (frames, submit_us) = encode_frames(config(codec, rate_control, 8_000_000), n, &[20]);
    assert_eq!(frames.len(), n as usize, "one access unit out per frame in");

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

    // What the real hardware encoder emits must satisfy the receiver's
    // bitstream check: keyframes are recognised as random-access pictures with
    // complete parameter sets, and P-frames are never mistaken for them.
    for (i, f) in frames.iter().enumerate() {
        let ps: Vec<&[u8]> = f.param_sets.iter().map(|p| p.as_slice()).collect();
        let verdict = opensky_protocol::nal::inspect(codec, &ps, &f.data);
        let expect = if f.keyframe { opensky_protocol::nal::Verdict::Keyframe } else { opensky_protocol::nal::Verdict::Dependent };
        assert_eq!(verdict, expect, "frame {i} (keyframe={})", f.keyframe);
        if !f.keyframe {
            // Even with a real keyframe's parameter sets attached.
            let key_ps: Vec<&[u8]> = frames[0].param_sets.iter().map(|p| p.as_slice()).collect();
            assert_eq!(opensky_protocol::nal::inspect(codec, &key_ps, &f.data), opensky_protocol::nal::Verdict::Dependent);
        }
    }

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
        // Synchronous decode returned picture i for access unit i: the decoder
        // holds nothing back either, and nothing was reordered.
        assert_eq!(pattern::read_index(&pb), Some(i as u32), "decoded frame {i} carries the wrong picture");
    }
    assert_eq!(dec.is_hardware(), Some(true));

    let enc_us: Vec<u64> = frames.iter().skip(2).map(|f| f.encode_us).collect();
    let avg = |v: &[u64]| v.iter().sum::<u64>() as f64 / v.len() as f64 / 1000.0;
    let max = |v: &[u64]| *v.iter().max().unwrap() as f64 / 1000.0;
    let p_bytes = frames.iter().filter(|f| !f.keyframe).map(|f| f.data.len()).sum::<usize>() / (n as usize - 2);
    eprintln!(
        "{codec:?}/{rate_control:?} {W}x{H}: encode avg {:.2} ms (max {:.2}), of which the encode() call blocks {:.2} ms; decode avg {:.2} ms (max {:.2}), keyframe {} B, P-frame avg {} B",
        avg(&enc_us),
        max(&enc_us),
        avg(&submit_us[2..]),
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
    let (frames, _) = encode_frames(config(Codec::H264, RateControl::LowLatency, 4_000_000), 4, &[]);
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
    let mut cfg = config(Codec::H264, RateControl::LowLatency, 1_000_000);
    cfg.max_bitrate_bps = 500_000;
    assert!(Encoder::new(cfg, |_| {}).is_err(), "ceiling below the starting bitrate");
}

/// A frame that is expensive to code: the desktop pattern with fresh noise over
/// a quarter of the picture, far more detail than a low bitrate can carry.
fn noisy_frame(pool: &PixelBufferPool, index: u32, seed: &mut u32) -> opensky_mac::PixelBuffer {
    let mut pb = pool.get().unwrap();
    pattern::draw(&mut pb, index);
    pb.with_planes_mut(|planes| {
        let y = &mut planes[0];
        for row in y.height / 4..y.height * 3 / 4 {
            for b in &mut y.data[row * y.stride + y.width / 4..row * y.stride + y.width * 3 / 4] {
                *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = 16 + ((*seed >> 24) % 200) as u8;
            }
        }
    })
    .unwrap();
    pb.freeze()
}

/// Changes the bitrate of a *running* session and checks the output follows.
#[test]
fn bitrate_changes_take_effect_mid_stream() {
    const PER_PHASE: u32 = 90; // 1.5 s per phase at 60 fps
    const SETTLE_US: u64 = 500_000; // ignore the first 0.5 s after each change
    for rc in [RateControl::LowLatency, RateControl::Classic] {
        let (enc, out) = collecting_encoder(config(Codec::H264, rc, 12_000_000));
        let pool = PixelBufferPool::new(W, H, NV12).unwrap();
        let mut seed = 0x1234_5678u32;
        let mut phases = Vec::new();
        for (phase, bitrate) in [12_000_000u32, 1_500_000, 12_000_000].into_iter().enumerate() {
            enc.set_bitrate(bitrate);
            let start = out.lock().unwrap().len();
            let dropped_before = enc.frames_dropped();
            let phase_start_us = now_us();
            for i in 0..PER_PHASE {
                let pb = noisy_frame(&pool, phase as u32 * PER_PHASE + i, &mut seed);
                submit(&enc, &pb, phase == 0 && i == 0);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            enc.flush();
            let phase_end_us = now_us();
            let frames = out.lock().unwrap();
            let emitted = frames.len() - start;
            let dropped = (enc.frames_dropped() - dropped_before) as usize;
            // Every submitted frame is accounted for: emitted, or deliberately
            // dropped by rate control (the low-latency controller sheds frames
            // rather than overshoot its budget).
            assert_eq!(emitted + dropped, PER_PHASE as usize, "{rc:?} phase {phase}");
            assert!(emitted >= 10, "{rc:?} phase {phase}: video must keep flowing, only {emitted} frames emitted");
            // Rate over wall-clock time, so dropped frames count as zero bytes.
            let settled: usize = frames[start..]
                .iter()
                .filter(|f| !f.keyframe && f.emitted_us >= phase_start_us + SETTLE_US)
                .map(|f| f.data.len())
                .sum();
            let secs = (phase_end_us - phase_start_us - SETTLE_US) as f64 / 1e6;
            eprintln!("  {rc:?} phase {phase} ({:.1} Mbps target): {emitted} emitted, {dropped} dropped by rate control", bitrate as f64 / 1e6);
            phases.push(settled as f64 * 8.0 / secs / 1e6);
        }
        assert_eq!(enc.failures().0, 0, "{rc:?}: {:?}", enc.failures());
        eprintln!("{rc:?}: measured {:.1} Mbps @12 target, {:.1} Mbps @1.5 target, {:.1} Mbps @12 target", phases[0], phases[1], phases[2]);
        assert!(phases[1] < phases[0] / 2.5, "{rc:?}: lowering the target must cut the rate ({phases:?})");
        assert!(phases[2] > phases[1] * 2.5, "{rc:?}: raising it again must restore the rate ({phases:?})");
        // The low-latency controller holds its target tightly (it sheds
        // frames to do so). The classic one never drops and is documented to
        // overshoot on content this hard, so it only gets a loose bound.
        let ceiling = if rc == RateControl::LowLatency { 2.4 } else { 4.5 };
        assert!(phases[1] < ceiling, "{rc:?}: a 1.5 Mbps target produced {:.1} Mbps", phases[1]);
        assert!(phases[1] > 0.3, "{rc:?}: the low phase must still carry video ({:.2} Mbps)", phases[1]);
    }
}

/// If an encoded frame is lost before it reaches the network, the frames after
/// it are useless to the receiver. The encoder must restart the chain itself.
#[test]
fn lost_output_forces_a_keyframe() {
    let (enc, out) = collecting_encoder(config(Codec::H264, RateControl::LowLatency, 8_000_000));
    let pool = PixelBufferPool::new(W, H, NV12).unwrap();
    for i in 0..3u32 {
        submit(&enc, &pattern_frame(&pool, i), i == 0);
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    assert_eq!(out.lock().unwrap().iter().map(|f| f.keyframe).collect::<Vec<_>>(), vec![true, false, false]);

    // The consumer reports it could not deliver frame 2.
    enc.mark_chain_broken();
    assert!(enc.chain_broken());
    // The next frame is submitted *without* asking for a keyframe...
    submit(&enc, &pattern_frame(&pool, 3), false);
    std::thread::sleep(std::time::Duration::from_millis(16));
    // ...and comes out as one anyway, complete with parameter sets.
    {
        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 4);
        assert!(frames[3].keyframe, "the frame after a lost output must be a keyframe");
        assert!(frames[3].param_sets.len() >= 2);
    }
    assert!(!enc.chain_broken(), "the keyframe heals the chain");
    submit(&enc, &pattern_frame(&pool, 4), false);
    enc.flush();
    assert!(!out.lock().unwrap()[4].keyframe, "back to P-frames afterwards");
    assert_eq!(enc.frames_suppressed(), 0);

    // A static screen: the same picture is submitted again, with the same
    // capture time, purely to obtain a keyframe. The encoder must accept the
    // repeat (it keeps presentation timestamps increasing itself).
    let still = pattern_frame(&pool, 5);
    let t = now_us();
    let times = FrameTimes { display_us: t, captured_us: t, ..Default::default() };
    enc.encode(&still, times, false).expect("first submission");
    enc.encode(&still, times, true).expect("identical resubmission");
    enc.encode(&still, FrameTimes { display_us: t - 1_000, ..times }, false).expect("an older timestamp is tolerated too");
    enc.flush();
    assert_eq!(enc.failures().0, 0, "{:?}", enc.failures());
    {
        let frames = out.lock().unwrap();
        assert_eq!(frames.len(), 8);
        assert!(frames[6].keyframe, "the resubmission produced the requested keyframe");
    }

    // The recovery keyframe decodes cleanly from a fresh decoder.
    let frames = out.lock().unwrap();
    let mut dec = Decoder::new();
    let ps: Vec<&[u8]> = frames[3].param_sets.iter().map(|p| p.as_slice()).collect();
    let pb = dec.decode(Codec::H264, &ps, &frames[3].data).unwrap().unwrap();
    assert_eq!(pattern::read_index(&pb), Some(3));
    let pb = dec.decode(Codec::H264, &[], &frames[4].data).unwrap().unwrap();
    assert_eq!(pattern::read_index(&pb), Some(4));
}

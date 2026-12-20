//! Measures hardware encode latency across resolutions, codecs and rate-control modes.
//!   cargo run --release -p opensky-codec --example encbench [frames]
//! Filter with env vars: SIZES=1920x1080,2560x1440 CODEC=h264|hevc FPS=60,120 RC=low-latency|classic
#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use opensky_capture::pattern;
    use opensky_codec::{Codec, EncodedFrame, Encoder, EncoderConfig, FrameTimes, RateControl};
    use opensky_mac::cv::{kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as NV12, PixelBufferPool};
    use opensky_protocol::clock::now_us;
    use std::sync::{Arc, Mutex};

    // QOS=ui runs the submitting thread at user-interactive QoS, like the host's encoder thread.
    if std::env::var("QOS").as_deref() == Ok("ui") {
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        let rc = unsafe { pthread_set_qos_class_self_np(0x21, 0) };
        println!("thread QoS -> user-interactive (rc {rc})");
    }
    let args: Vec<String> = std::env::args().collect();
    let frames: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(180);
    let sizes: Vec<(usize, usize)> = match std::env::var("SIZES") {
        Ok(v) => v.split(',').map(|s| { let (a, b) = s.split_once('x').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) }).collect(),
        Err(_) => vec![(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)],
    };
    let codecs: Vec<Codec> = match std::env::var("CODEC").as_deref() { Ok("h264") => vec![Codec::H264], Ok("hevc") => vec![Codec::Hevc], _ => vec![Codec::H264, Codec::Hevc] };
    let rates: Vec<u32> = match std::env::var("FPS") { Ok(v) => v.split(',').map(|s| s.parse().unwrap()).collect(), Err(_) => vec![60, 120] };
    let modes: Vec<RateControl> = match std::env::var("RC").as_deref() {
        Ok("low-latency") => vec![RateControl::LowLatency],
        Ok("classic") => vec![RateControl::Classic],
        _ => vec![RateControl::LowLatency, RateControl::Classic],
    };
    for (w, h) in sizes {
        for &codec in &codecs {
            for &fps in &rates {
              for &rate_control in &modes {
                let stats: Arc<Mutex<(Vec<u64>, usize, usize)>> = Arc::default();
                let sink = stats.clone();
                let cfg = EncoderConfig { codec, width: w as u32, height: h as u32, fps, bitrate_bps: 15_000_000, max_bitrate_bps: 15_000_000, keyframe_interval_s: None, rate_control };
                let enc = match Encoder::new(cfg, move |f: EncodedFrame<'_>| {
                    let mut s = sink.lock().unwrap();
                    s.0.push(f.encode_end_us - f.times.encode_start_us);
                    if f.keyframe { s.2 = f.data.len() } else { s.1 += f.data.len() }
                }) {
                    Ok(e) => e,
                    Err(e) => {
                        println!("{w}x{h} {codec:?} @{fps}: {e}");
                        continue;
                    }
                };
                let pool = PixelBufferPool::new(w, h, NV12).unwrap();
                let interval = std::time::Duration::from_micros(1_000_000 / fps as u64);
                let mut submit_us: Vec<u64> = Vec::new();
                let mut next = std::time::Instant::now();
                for i in 0..frames {
                    let mut pb = pool.get().unwrap();
                    pattern::draw(&mut pb, i as u32);
                    let pb = pb.freeze();
                    next += interval;
                    if let Some(d) = next.checked_duration_since(std::time::Instant::now()) {
                        std::thread::sleep(d);
                    }
                    let t = now_us();
                    enc.encode(&pb, FrameTimes { display_us: t, captured_us: t, ..Default::default() }, i == 0).unwrap();
                    submit_us.push(now_us() - t);
                }
                enc.flush();
                let s = stats.lock().unwrap();
                if s.0.len() < 10 {
                    println!("{w}x{h} {codec:?} @{fps}fps: only {} frames produced, failures {:?}", s.0.len(), enc.failures());
                    continue;
                }
                let mut v = s.0[5.min(s.0.len())..].to_vec();
                v.sort();
                let pct = |p: f64| v[((v.len() - 1) as f64 * p) as usize] as f64 / 1000.0;
                println!(
                    "{w}x{h} {codec:?} @{fps}fps {:<10} : encode p50 {:.2} ms  p95 {:.2}  max {:.2} (encode() call blocks p50 {:.2}) | key {:>7} B, P avg {:>6} B = {:.1} Mbps | dropped {}",
                    format!("{rate_control:?}"),
                    pct(0.5), pct(0.95), pct(1.0),
                    { submit_us.sort(); submit_us[submit_us.len() / 2] as f64 / 1000.0 },
                    s.2, s.1 / (s.0.len().max(2) - 1),
                    (s.1 as f64 * 8.0) / (frames as f64 / fps as f64) / 1e6,
                    enc.frames_dropped(),
                );
              }
            }
        }
    }
}

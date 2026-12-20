//! Lists displays and measures ScreenCaptureKit delivery latency.
//!   cargo run --release -p opensky-capture --example capture_probe [seconds] [queue_depth]
#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use opensky_capture::{list_displays, CaptureConfig, ScreenCapture};
    use std::sync::{Arc, Mutex};

    let args: Vec<String> = std::env::args().collect();
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let queue_depth: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2);

    let displays = match list_displays() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("capture unavailable: {e}");
            std::process::exit(2);
        }
    };
    for d in &displays {
        println!(
            "display {}: id {} {}x{} pt, {}x{} px{}",
            d.index, d.display_id, d.width, d.height, d.pixel_width, d.pixel_height,
            if d.is_main { " (main)" } else { "" }
        );
    }

    #[derive(Default)]
    struct Stats(Vec<u64>, u32, (usize, usize), bool);
    let stats: Arc<Mutex<Stats>> = Arc::default();
    let sink = stats.clone();
    let cfg = CaptureConfig { queue_depth, ..Default::default() };
    let cap = ScreenCapture::start(
        cfg,
        Box::new(move |f| {
            let mut s = sink.lock().unwrap();
            s.0.push(f.captured_us - f.display_us);
            s.1 = f.pixel_buffer.pixel_format();
            s.2 = (f.pixel_buffer.width(), f.pixel_buffer.height());
            s.3 = !f.pixel_buffer.io_surface().is_null();
        }),
        |why| eprintln!("stream stopped: {why}"),
    )
    .unwrap_or_else(|e| {
        eprintln!("could not start capture: {e}");
        std::process::exit(2);
    });
    println!("capturing display {} at {:?} for {secs}s (queue depth {queue_depth})", cap.display().index, cap.size());
    std::thread::sleep(std::time::Duration::from_secs(secs));
    drop(cap);

    let s = stats.lock().unwrap();
    if s.0.is_empty() {
        println!("no frames delivered (screen was static?)");
        return;
    }
    let mut v = s.0.clone();
    v.sort();
    let pct = |p: f64| v[((v.len() - 1) as f64 * p) as usize] as f64 / 1000.0;
    println!(
        "{} frames ({:.1} fps), format {:?}, {}x{}, iosurface={} | display→callback p50 {:.2} ms, p95 {:.2}, max {:.2}",
        v.len(),
        v.len() as f64 / secs as f64,
        String::from_utf8_lossy(&s.1.to_be_bytes()),
        s.2 .0, s.2 .1, s.3,
        pct(0.5), pct(0.95), pct(1.0)
    );
}

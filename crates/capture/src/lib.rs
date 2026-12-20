//! Frame sources for the host.
//!
//! * [`ScreenCapture`] — ScreenCaptureKit. Frames arrive as IOSurface-backed
//!   NV12 `CVPixelBuffer`s that were composited and scaled on the GPU; nothing
//!   is ever read back to the CPU.
//! * [`TestSource`] — a synthetic, desktop-like animation with an embedded frame
//!   counter. Needs no permissions, so the whole pipeline can be exercised and
//!   measured in CI or over SSH.
//!
//! Both deliver [`CapturedFrame`]s to a callback. The callback runs on the
//! capture thread and must return quickly: hand the frame off and get out.
#![cfg(target_os = "macos")]

pub mod pattern;
mod sck;

pub use pattern::TestSource;
pub use sck::{list_displays, CaptureConfig, CaptureError, DisplayInfo, ScreenCapture};

use opensky_mac::PixelBuffer;

/// A frame straight from the compositor (or the synthetic source).
#[derive(Clone)]
pub struct CapturedFrame {
    pub pixel_buffer: PixelBuffer,
    /// Host-clock time the frame's content was composited.
    pub display_us: u64,
    /// Host-clock time the capture callback fired.
    pub captured_us: u64,
}

/// Callback invoked for every captured frame.
pub type FrameSink = Box<dyn Fn(CapturedFrame) + Send + Sync + 'static>;

/// Largest even-sized `(width, height)` that fits `max` while preserving the
/// aspect ratio of `native`. Never upscales.
pub fn fit_size(native: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (nw, nh) = (native.0.max(2) as f64, native.1.max(2) as f64);
    let scale = (max.0.max(2) as f64 / nw).min(max.1.max(2) as f64 / nh).min(1.0);
    let even = |v: f64| ((v.round() as u32) & !1).max(2);
    (even(nw * scale), even(nh * scale))
}

#[cfg(test)]
mod tests {
    use super::fit_size;

    #[test]
    fn fit_size_preserves_aspect_and_evenness() {
        assert_eq!(fit_size((3456, 2234), (1920, 1200)), (1856, 1200));
        assert_eq!(fit_size((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit_size((1280, 720), (1920, 1080)), (1280, 720), "never upscale");
        assert_eq!(fit_size((1921, 1081), (4000, 4000)), (1920, 1080), "odd sizes round to even");
        assert_eq!(fit_size((0, 0), (0, 0)), (2, 2));
        let (w, h) = fit_size((5120, 2880), (2560, 1600));
        assert!(w <= 2560 && h <= 1600 && w % 2 == 0 && h % 2 == 0);
        assert_eq!((w, h), (2560, 1440));
    }
}

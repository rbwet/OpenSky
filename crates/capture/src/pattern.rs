//! Synthetic frame source: a fake desktop with a scrolling "document" window,
//! so the encoder sees realistic screen content (flat regions, hard edges,
//! partial motion) rather than noise or a still image.
//!
//! The top-left corner carries the frame index as a 32-cell barcode, which
//! survives lossy coding and lets tests verify exactly which frame was decoded.

use crate::{CapturedFrame, FrameSink};
use opensky_mac::cv::{kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, PixelBuffer, PixelBufferPool, WritablePixelBuffer};
use opensky_protocol::clock::now_us;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Side of one barcode cell in luma pixels.
pub const CELL: usize = 16;
const BITS: usize = 32;

/// Minimum frame size the pattern (and its barcode) fits in.
pub const MIN_WIDTH: usize = CELL * BITS;
pub const MIN_HEIGHT: usize = CELL * 4;

/// Draws frame `index` into an NV12 buffer.
pub fn draw(pb: &mut WritablePixelBuffer, index: u32) {
    pb.with_planes_mut(|planes| {
        let (y, rest) = planes.split_at_mut(1);
        let y = &mut y[0];
        let (w, h) = (y.width, y.height);

        // Row templates, built once per frame and copied per row.
        let mut desktop = vec![0u8; w];
        for (x, px) in desktop.iter_mut().enumerate() {
            *px = 58 + ((x / 96) % 2) as u8 * 6;
        }
        let (wx0, wx1) = (w / 5, w - w / 5);
        let (wy0, wy1) = (h / 6, h - h / 6);
        let mut blank = desktop.clone();
        blank[wx0..wx1].fill(225);
        let scroll = index as usize * 5;

        for row in 0..h {
            let line = &mut y.data[row * y.stride..row * y.stride + w];
            if row < wy0 || row >= wy1 {
                line.copy_from_slice(&desktop);
                continue;
            }
            line.copy_from_slice(&blank);
            // "Text": 10px glyph rows separated by 8px leading, scrolling upward.
            let doc_row = row - wy0 + scroll;
            let text_line = doc_row / 18;
            if doc_row % 18 < 10 {
                let mut seed = (text_line as u32).wrapping_mul(2654435761) | 1;
                let mut x = wx0 + 24;
                let end = wx1 - 24 - (seed as usize % (w / 6).max(1));
                while x + 8 < end {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let glyph = 3 + (seed % 5) as usize;
                    if !seed.is_multiple_of(7) {
                        line[x..x + glyph].fill(35);
                    }
                    x += glyph + 2;
                }
            }
        }

        // Frame-index barcode, most significant bit first.
        if w >= MIN_WIDTH && h >= CELL {
            for row in 0..CELL {
                let line = &mut y.data[row * y.stride..row * y.stride + MIN_WIDTH];
                for bit in 0..BITS {
                    let on = (index >> (BITS - 1 - bit)) & 1 == 1;
                    line[bit * CELL..(bit + 1) * CELL].fill(if on { 235 } else { 16 });
                }
            }
        }

        let uv = &mut rest[0];
        for row in 0..uv.height {
            uv.data[row * uv.stride..row * uv.stride + uv.width * 2].fill(128);
        }
    })
    .expect("lock pattern buffer");
}

/// Reads the frame index back out of a (possibly lossily coded) NV12 frame.
pub fn read_index(pb: &PixelBuffer) -> Option<u32> {
    pb.with_planes(|planes| {
        let y = &planes[0];
        if y.width < MIN_WIDTH || y.height < CELL {
            return None;
        }
        let row = CELL / 2;
        let line = &y.data[row * y.stride..row * y.stride + MIN_WIDTH];
        let mut index = 0u32;
        for bit in 0..BITS {
            let v = line[bit * CELL + CELL / 2];
            // Reject mushy values: a real barcode cell is near 16 or 235.
            if (64..=190).contains(&v) {
                return None;
            }
            index = (index << 1) | (v > 127) as u32;
        }
        Some(index)
    })
    .flatten()
}

/// Generates pattern frames at a fixed rate on its own thread.
pub struct TestSource {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestSource {
    pub fn start(width: u32, height: u32, fps: u32, sink: FrameSink) -> Option<Self> {
        Self::start_limited(width, height, fps, None, sink)
    }

    /// Like [`TestSource::start`], but after `limit` frames it goes quiet —
    /// like a screen that has stopped changing. (ScreenCaptureKit delivers
    /// nothing while the screen is static, and recovery has to work then too.)
    pub fn start_limited(width: u32, height: u32, fps: u32, limit: Option<u32>, sink: FrameSink) -> Option<Self> {
        let (w, h) = ((width as usize).max(MIN_WIDTH) & !1, (height as usize).max(MIN_HEIGHT) & !1);
        let pool = PixelBufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let interval = Duration::from_micros(1_000_000 / fps.max(1) as u64);
        let thread = std::thread::Builder::new()
            .name("opensky-test-source".into())
            .spawn(move || {
                let mut next = Instant::now();
                let mut index = 0u32;
                while !flag.load(Ordering::Relaxed) {
                    if limit.is_some_and(|n| index >= n) {
                        // Static screen: no more frames, but stay alive.
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    let Some(mut pb) = pool.get() else {
                        std::thread::sleep(interval);
                        continue;
                    };
                    pb.tag_bt709();
                    draw(&mut pb, index);
                    // Drawing is finished: from here on the frame is immutable.
                    let pb = pb.freeze();
                    next += interval;
                    match next.checked_duration_since(Instant::now()) {
                        Some(wait) => std::thread::sleep(wait),
                        None => next = Instant::now(), // fell behind; don't burst to catch up
                    }
                    // "Displayed" the moment it is released, like a compositor flip.
                    let t = now_us();
                    sink(CapturedFrame { pixel_buffer: pb, display_us: t, captured_us: t });
                    index = index.wrapping_add(1);
                }
            })
            .ok()?;
        Some(Self { stop, thread: Some(thread) })
    }
}

impl Drop for TestSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn barcode_roundtrip() {
        let pool = PixelBufferPool::new(640, 360, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange).unwrap();
        for index in [0u32, 1, 2, 255, 0xDEAD_BEEF, u32::MAX] {
            let mut pb = pool.get().unwrap();
            draw(&mut pb, index);
            let pb = pb.freeze();
            assert_eq!(read_index(&pb), Some(index));
            assert!(!pb.io_surface().is_null());
        }
    }

    #[test]
    fn limited_source_goes_static() {
        let got: Arc<Mutex<Vec<u32>>> = Arc::default();
        let sink = got.clone();
        let src = TestSource::start_limited(640, 360, 200, Some(10), Box::new(move |f| {
            sink.lock().unwrap().push(read_index(&f.pixel_buffer).unwrap());
        }))
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        drop(src); // must still stop promptly while idle
        assert_eq!(*got.lock().unwrap(), (0..10).collect::<Vec<u32>>(), "exactly the first ten frames, then nothing");
    }

    #[test]
    fn source_paces_and_counts() {
        let got: Arc<Mutex<Vec<(u32, u64)>>> = Arc::default();
        let sink = got.clone();
        let src = TestSource::start(640, 360, 100, Box::new(move |f| {
            sink.lock().unwrap().push((read_index(&f.pixel_buffer).unwrap(), f.display_us));
        }))
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        drop(src);
        let got = got.lock().unwrap();
        assert!((20..=32).contains(&got.len()), "~30 frames in 300 ms at 100 fps, got {}", got.len());
        for (i, (index, _)) in got.iter().enumerate() {
            assert_eq!(*index, i as u32, "indices are consecutive");
        }
        assert!(got.windows(2).all(|w| w[1].1 > w[0].1), "timestamps increase");
    }
}

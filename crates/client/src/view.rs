//! Geometry for mapping the window onto the remote display.

/// The rectangle (in window pixels) the video occupies when aspect-fitted and
/// centred in a window: `(x, y, width, height)`.
pub fn video_rect(window: (f64, f64), video: (u32, u32)) -> (f64, f64, f64, f64) {
    let (ww, wh) = (window.0.max(1.0), window.1.max(1.0));
    let (vw, vh) = (video.0.max(1) as f64, video.1.max(1) as f64);
    let scale = (ww / vw).min(wh / vh);
    let (w, h) = (vw * scale, vh * scale);
    ((ww - w) / 2.0, (wh - h) / 2.0, w, h)
}

/// Converts a pointer position in window pixels to a normalised position on
/// the remote display, clamped to its edges (so dragging out of the window
/// pins the remote pointer to the border rather than losing it).
pub fn normalize(pos: (f64, f64), window: (f64, f64), video: (u32, u32)) -> (f32, f32) {
    let (x, y, w, h) = video_rect(window, video);
    let nx = ((pos.0 - x) / w.max(1.0)).clamp(0.0, 1.0);
    let ny = ((pos.1 - y) / h.max(1.0)).clamp(0.0, 1.0);
    (nx as f32, ny as f32)
}

/// A window size (in logical points) that shows `video` 1:1 where possible but
/// never exceeds `max` (the usable screen area), preserving aspect ratio.
pub fn initial_window_size(video: (u32, u32), scale_factor: f64, max: (f64, f64)) -> (f64, f64) {
    let scale_factor = if scale_factor > 0.0 { scale_factor } else { 1.0 };
    let (w, h) = (video.0.max(1) as f64 / scale_factor, video.1.max(1) as f64 / scale_factor);
    let shrink = (max.0.max(100.0) / w).min(max.1.max(100.0) / h).min(1.0);
    ((w * shrink).round().max(160.0), (h * shrink).round().max(100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_fit_has_no_bars() {
        assert_eq!(video_rect((1920.0, 1080.0), (1920, 1080)), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(video_rect((960.0, 540.0), (1920, 1080)), (0.0, 0.0, 960.0, 540.0));
    }

    #[test]
    fn letterbox_and_pillarbox() {
        // Window taller than the video: bars above and below.
        assert_eq!(video_rect((1000.0, 1000.0), (2000, 1000)), (0.0, 250.0, 1000.0, 500.0));
        // Window wider than the video: bars left and right.
        assert_eq!(video_rect((2000.0, 500.0), (1000, 1000)), (750.0, 0.0, 500.0, 500.0));
    }

    #[test]
    fn pointer_maps_into_the_video_and_clamps_in_the_bars() {
        let (win, video) = ((1000.0, 1000.0), (2000, 1000));
        assert_eq!(normalize((500.0, 500.0), win, video), (0.5, 0.5));
        assert_eq!(normalize((0.0, 250.0), win, video), (0.0, 0.0));
        assert_eq!(normalize((1000.0, 750.0), win, video), (1.0, 1.0));
        // In the letterbox bars, or outside the window entirely.
        assert_eq!(normalize((500.0, 10.0), win, video), (0.5, 0.0));
        assert_eq!(normalize((-50.0, 2000.0), win, video), (0.0, 1.0));
    }

    #[test]
    fn degenerate_sizes_do_not_divide_by_zero() {
        let (x, y) = normalize((5.0, 5.0), (0.0, 0.0), (0, 0));
        assert!(x.is_finite() && y.is_finite());
    }

    #[test]
    fn initial_size_respects_scale_and_screen() {
        // A 1920x1080 stream on a 2x display is 960x540 points.
        assert_eq!(initial_window_size((1920, 1080), 2.0, (1512.0, 900.0)), (960.0, 540.0));
        // On a 1x display it would be 1920x1080 points: too big, so it shrinks to fit.
        assert_eq!(initial_window_size((1920, 1080), 1.0, (1512.0, 900.0)), (1512.0, 851.0));
        assert_eq!(initial_window_size((1920, 1080), 0.0, (4000.0, 4000.0)), (1920.0, 1080.0));
    }
}

//! Latency accounting.
//!
//! Every frame carries the host-clock times of its early life (composited,
//! captured, encoder in, encoder out). The client adds its own (reassembled,
//! decoder in, decoder out, presented) and, using the clock offset estimated by
//! ping/pong, turns them into one timeline. What is reported is the time from
//! the frame being **composited on the host** to it being **handed to the
//! client's compositor**.
//!
//! That is not quite glass-to-glass: it excludes the host display's own
//! scan-out (irrelevant — nobody is looking at it) and the client compositor's
//! wait for its next refresh plus panel response (typically 4-12 ms at 120 Hz,
//! 8-25 ms at 60 Hz), which software cannot observe. Use a camera if you need
//! the true figure.

use opensky_protocol::wire::FrameMeta;

/// Client-clock timestamps for one frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientTimes {
    /// Last fragment arrived and the frame was reassembled.
    pub received_us: u64,
    /// Handed to the hardware decoder.
    pub decode_start_us: u64,
    /// Decoder returned the picture.
    pub decoded_us: u64,
    /// Picture handed to the compositor.
    pub presented_us: u64,
}

/// Per-stage durations for one frame, microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stages {
    /// Composited on the host → capture callback.
    pub capture: u64,
    /// Capture callback → submitted to the encoder (slot + pacing).
    pub encode_wait: u64,
    pub encode: u64,
    /// Encoder output → fully reassembled on the client (fragmentation, QUIC,
    /// the wire, reassembly). Includes any clock-offset error.
    pub network: u64,
    /// Reassembled → decoder in.
    pub decode_wait: u64,
    pub decode: u64,
    pub present: u64,
    pub total: u64,
}

impl Stages {
    /// `offset_us` is `host_clock - client_clock`.
    pub fn compute(meta: &FrameMeta, t: &ClientTimes, offset_us: i64) -> Stages {
        // Everything is moved onto the host clock, where the frame started.
        let to_host = |client_us: u64| (client_us as i128 + offset_us as i128).clamp(0, u64::MAX as i128) as u64;
        let d = |later: u64, earlier: u64| later.saturating_sub(earlier);
        let mut s = Stages {
            capture: d(meta.captured_us(), meta.display_us),
            encode_wait: d(meta.encode_start_us(), meta.captured_us()),
            encode: d(meta.encode_end_us(), meta.encode_start_us()),
            network: 0,
            decode_wait: d(t.decode_start_us, t.received_us),
            decode: d(t.decoded_us, t.decode_start_us),
            present: d(t.presented_us, t.decoded_us),
            total: d(to_host(t.presented_us), meta.display_us),
        };
        // Every other stage is a difference of two readings of one clock, so
        // it is exact. The network stage is the only one that spans both
        // clocks, so it is defined as "the rest": that way the stages always
        // add up to the total, and any clock-offset error lands in one place
        // (network and total), where it is expected.
        let same_clock = s.capture + s.encode_wait + s.encode + s.decode_wait + s.decode + s.present;
        // The exactly-measured stages are a floor for the total: if the
        // cross-clock estimate comes out lower, the offset estimate is off by
        // at least the difference (the network cannot take negative time).
        s.total = s.total.max(same_clock);
        s.network = s.total - same_clock;
        s
    }
}

/// Aggregates presented frames over a reporting interval.
#[derive(Default)]
pub struct Window {
    frames: Vec<Stages>,
    keyframes: u32,
    /// Frames presented without a latency sample (clock offset not yet known).
    untimed: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// Frames presented, and the rate they were presented at.
    pub frames: u32,
    pub fps: f32,
    /// Rate at which frames arrived (were fully reassembled). Higher than
    /// `fps` while the decoder is catching up.
    pub received_fps: f32,
    /// Video actually received, whether or not it was shown.
    pub mbps: f32,
    /// Keyframes among the presented frames.
    pub keyframes: u32,
    /// Mean per-stage times and total latency, milliseconds.
    pub mean: StageMs,
    pub total_p50_ms: f32,
    pub total_p95_ms: f32,
    pub total_max_ms: f32,
    /// False until the clock offset is known; the latency fields are then zero.
    pub timed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageMs {
    pub capture: f32,
    pub encode_wait: f32,
    pub encode: f32,
    pub network: f32,
    pub decode_wait: f32,
    pub decode: f32,
    pub present: f32,
    pub total: f32,
}

impl Window {
    /// Records one presented frame.
    pub fn record(&mut self, stages: Option<Stages>, keyframe: bool) {
        match stages {
            Some(s) => self.frames.push(s),
            None => self.untimed += 1,
        }
        self.keyframes += keyframe as u32;
    }

    /// Mean total latency so far, microseconds (for the report sent to the host).
    pub fn mean_total_us(&self) -> u32 {
        if self.frames.is_empty() {
            return 0;
        }
        (self.frames.iter().map(|s| s.total).sum::<u64>() / self.frames.len() as u64).min(u32::MAX as u64) as u32
    }

    /// Summarises the interval of `elapsed_us` and resets. `frames_received`
    /// and `bytes_received` are what arrived on the network in that interval
    /// (counted at reassembly, independent of what was decoded or shown).
    pub fn take(&mut self, elapsed_us: u64, frames_received: u64, bytes_received: u64) -> Summary {
        let secs = (elapsed_us.max(1)) as f32 / 1e6;
        let n = self.frames.len();
        let count = n as u32 + self.untimed;
        let mut summary = Summary {
            frames: count,
            fps: count as f32 / secs,
            received_fps: frames_received as f32 / secs,
            mbps: bytes_received as f32 * 8.0 / secs / 1e6,
            keyframes: self.keyframes,
            timed: n > 0,
            ..Default::default()
        };
        if n > 0 {
            let mean = |f: fn(&Stages) -> u64| self.frames.iter().map(f).sum::<u64>() as f32 / n as f32 / 1000.0;
            summary.mean = StageMs {
                capture: mean(|s| s.capture),
                encode_wait: mean(|s| s.encode_wait),
                encode: mean(|s| s.encode),
                network: mean(|s| s.network),
                decode_wait: mean(|s| s.decode_wait),
                decode: mean(|s| s.decode),
                present: mean(|s| s.present),
                total: mean(|s| s.total),
            };
            let mut totals: Vec<u64> = self.frames.iter().map(|s| s.total).collect();
            totals.sort_unstable();
            let pct = |p: f32| totals[((n - 1) as f32 * p).round() as usize] as f32 / 1000.0;
            summary.total_p50_ms = pct(0.5);
            summary.total_p95_ms = pct(0.95);
            summary.total_max_ms = pct(1.0);
        }
        *self = Window::default();
        summary
    }
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.0} fps  {:.1} Mbps", self.fps, self.mbps)?;
        if self.timed {
            let m = &self.mean;
            // Waiting is shown separately from working: a queue building up
            // is the thing to notice, and it would hide inside a sum.
            write!(
                f,
                "  latency {:.1} ms (p95 {:.1}, max {:.1})  [capture {:.1} · wait {:.1} · encode {:.1} · network {:.1} · wait {:.1} · decode {:.1} · present {:.1}]",
                m.total, self.total_p95_ms, self.total_max_ms, m.capture, m.encode_wait, m.encode, m.network, m.decode_wait, m.decode, m.present,
            )?;
        } else if self.frames > 0 {
            write!(f, "  latency: measuring…")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensky_protocol::msg::Codec;

    fn meta() -> FrameMeta {
        FrameMeta {
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            display_us: 10_000_000,
            captured_delta_us: 1_000,
            encode_start_delta_us: 1_200,
            encode_end_delta_us: 6_700,
        }
    }

    #[test]
    fn stages_add_up_across_clocks() {
        // The host clock is 9 s ahead of the client clock.
        let offset = 9_000_000i64;
        let t = ClientTimes { received_us: 1_007_500, decode_start_us: 1_007_600, decoded_us: 1_008_600, presented_us: 1_008_900 };
        let s = Stages::compute(&meta(), &t, offset);
        assert_eq!(s.capture, 1_000);
        assert_eq!(s.encode_wait, 200);
        assert_eq!(s.encode, 5_500);
        assert_eq!(s.network, 800, "encoder out at host 10_006_700, received at host 10_007_500");
        assert_eq!(s.decode_wait, 100);
        assert_eq!(s.decode, 1_000);
        assert_eq!(s.present, 300);
        assert_eq!(s.total, 8_900);
        assert_eq!(s.capture + s.encode_wait + s.encode + s.network + s.decode_wait + s.decode + s.present, s.total, "no time is unaccounted for");
    }

    #[test]
    fn a_wrong_offset_cannot_make_latency_negative_or_panic() {
        let t = ClientTimes { received_us: 5, decode_start_us: 6, decoded_us: 7, presented_us: 8 };
        // An absurd offset: the cross-clock estimate is useless, so the total
        // falls back to what was measured exactly (6_700 on the host + 3 here).
        let s = Stages::compute(&meta(), &t, -1_000_000_000);
        assert_eq!((s.network, s.total), (0, 6_703), "clamped to the exactly-measured floor, not wrapped");

        // An offset that is off by a few milliseconds (asymmetric route) moves
        // the network figure and the total together; the stages still add up.
        for error in [-3_000i64, -500, 0, 500, 3_000] {
            let t = ClientTimes { received_us: 1_007_500, decode_start_us: 1_007_600, decoded_us: 1_008_600, presented_us: 1_008_900 };
            let s = Stages::compute(&meta(), &t, 9_000_000 + error);
            let parts = s.capture + s.encode_wait + s.encode + s.network + s.decode_wait + s.decode + s.present;
            assert_eq!(parts, s.total, "offset error {error}: the stages must always add up to the total");
            // The true figures are network 800 and total 8_900; an offset
            // error shifts both by the same amount, floored at zero network.
            assert_eq!(s.network, (800 + error).max(0) as u64);
            assert_eq!(s.total, 8_100 + s.network);
        }
        let s = Stages::compute(&meta(), &t, i64::MAX);
        assert!(s.total > 0);
        let hostile = FrameMeta { display_us: u64::MAX, ..meta() };
        let s = Stages::compute(&hostile, &t, 0);
        assert_eq!((s.total, s.network), (3, 0), "saturating host times leave only the client-side stages");
    }

    #[test]
    fn window_summary() {
        let mut w = Window::default();
        for total in [10_000u64, 12_000, 14_000, 40_000] {
            w.record(Some(Stages { total, encode: 5_000, ..Default::default() }), false);
        }
        w.record(None, true); // presented before the clock offset was known
        assert_eq!(w.mean_total_us(), 19_000);
        // Eight frames (200 kB) arrived in this half second; five were shown.
        let s = w.take(500_000, 8, 200_000);
        assert_eq!(s.frames, 5);
        assert_eq!(s.fps, 10.0);
        assert_eq!(s.received_fps, 16.0, "arrival rate is reported separately from presentation rate");
        assert_eq!(s.keyframes, 1);
        assert!((s.mbps - 3.2).abs() < 1e-3, "200 kB received in half a second, shown or not");
        assert!(s.timed);
        assert_eq!(s.mean.total, 19.0);
        assert_eq!(s.mean.encode, 5.0);
        assert_eq!((s.total_p50_ms, s.total_max_ms), (14.0, 40.0));
        assert_eq!(s.total_p95_ms, 40.0);
        let text = s.to_string();
        assert!(text.contains("10 fps") && text.contains("latency 19.0 ms"), "{text}");

        // The window resets.
        let empty = w.take(1_000_000, 0, 0);
        assert_eq!((empty.frames, empty.timed), (0, false));
        assert_eq!(empty.to_string(), "0 fps  0.0 Mbps");
    }
}

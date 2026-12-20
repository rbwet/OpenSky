//! Adaptive bitrate and frame rate.
//!
//! The controller's job is to keep the send queue empty. Video that waits in a
//! queue is latency, so at the first sign that the path cannot carry the
//! current rate — loss, a growing send backlog, or round-trip time rising above
//! its floor — the bitrate is cut hard, and it is rebuilt gradually afterwards.
//! When the bitrate floor is not enough, the frame rate is halved as well.

/// Measurements for one control interval.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sample {
    pub now_us: u64,
    /// Smoothed round-trip time reported by QUIC.
    pub rtt_us: u64,
    /// QUIC packets sent / declared lost during the interval.
    pub sent_packets: u64,
    pub lost_packets: u64,
    /// Datagram bytes queued in QUIC and not yet transmitted.
    pub backlog_bytes: usize,
    /// Video payload bytes handed to QUIC during the interval.
    pub sent_bytes: u64,
    /// Frames the client reported as lost during the interval.
    pub client_frames_lost: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub bitrate_bps: u32,
    pub fps: u32,
}

#[derive(Debug, Clone)]
pub struct RateConfig {
    pub min_bps: u32,
    pub max_bps: u32,
    pub start_bps: u32,
    pub max_fps: u32,
    pub min_fps: u32,
}

pub struct RateController {
    cfg: RateConfig,
    bps: u32,
    fps: u32,
    /// Lowest RTT seen recently: the uncongested baseline.
    rtt_floor_us: u64,
    rtt_floor_at_us: u64,
    last_decrease_us: u64,
    last_increase_us: u64,
    last_sample_us: u64,
    /// Until the first congestion signal, grow fast (like TCP slow start).
    probing: bool,
    /// Consecutive congested intervals spent at the bitrate floor.
    floor_strikes: u32,
    calm_since_us: u64,
    /// Consecutive cuts made because of elevated RTT alone, and the RTT at the
    /// first of them. If cutting does not bring the RTT down, the delay was
    /// never ours to fix (a longer route, a VPN hop) and becomes the new floor.
    delay_strikes: u32,
    delay_rtt_us: u64,
}

const DECREASE_HOLD_US: u64 = 300_000;
const INCREASE_EVERY_US: u64 = 200_000;
const RTT_FLOOR_WINDOW_US: u64 = 10_000_000;
const DELAY_STRIKES: u32 = 3;

impl RateController {
    pub fn new(cfg: RateConfig) -> Self {
        let bps = cfg.start_bps.clamp(cfg.min_bps, cfg.max_bps);
        let fps = cfg.max_fps;
        Self {
            cfg,
            bps,
            fps,
            rtt_floor_us: u64::MAX,
            rtt_floor_at_us: 0,
            last_decrease_us: 0,
            last_increase_us: 0,
            last_sample_us: 0,
            probing: true,
            floor_strikes: 0,
            calm_since_us: 0,
            delay_strikes: 0,
            delay_rtt_us: 0,
        }
    }

    pub fn current(&self) -> Decision {
        Decision { bitrate_bps: self.bps, fps: self.fps }
    }

    /// The encoder produced a frame too large to send at all. Halve the bitrate
    /// immediately (no hold-off): retrying at the same size cannot succeed.
    pub fn frame_too_large(&mut self, now_us: u64) -> Option<Decision> {
        let before = self.current();
        self.probing = false;
        self.last_decrease_us = now_us;
        self.bps = (self.bps / 2).max(self.cfg.min_bps);
        let after = self.current();
        (after != before).then_some(after)
    }

    /// Feeds one interval's measurements; returns the new target if it changed.
    pub fn update(&mut self, s: &Sample) -> Option<Decision> {
        let before = self.current();
        let interval_us = if self.last_sample_us == 0 { 100_000 } else { s.now_us.saturating_sub(self.last_sample_us).max(1) };
        self.last_sample_us = s.now_us;

        // Track the RTT floor over a sliding window so a route change that
        // raises the baseline is not mistaken for permanent congestion.
        if s.rtt_us > 0 && (s.rtt_us <= self.rtt_floor_us || s.now_us.saturating_sub(self.rtt_floor_at_us) > RTT_FLOOR_WINDOW_US) {
            self.rtt_floor_us = s.rtt_us;
            self.rtt_floor_at_us = s.now_us;
        }

        let loss = if s.sent_packets >= 20 { s.lost_packets as f64 / s.sent_packets as f64 } else { 0.0 };
        // More than ~2 frames' worth of bytes queued means we are outrunning the link.
        let frame_bytes = (self.bps as u64 / 8 / self.fps.max(1) as u64).max(1_500);
        let backlogged = s.backlog_bytes as u64 > frame_bytes * 2;
        let delayed = self.rtt_floor_us != u64::MAX && s.rtt_us > self.rtt_floor_us * 2 + 10_000;
        let lossy = loss > 0.02 || s.client_frames_lost >= 3;
        let congested = backlogged || delayed || lossy;
        let delay_only = delayed && !backlogged && !lossy;
        if !delay_only {
            self.delay_strikes = 0;
        }

        if congested {
            self.probing = false;
            self.calm_since_us = 0;
            if s.now_us.saturating_sub(self.last_decrease_us) >= DECREASE_HOLD_US {
                self.last_decrease_us = s.now_us;
                if delay_only {
                    if self.delay_strikes == 0 {
                        self.delay_rtt_us = s.rtt_us;
                    }
                    self.delay_strikes += 1;
                    // Three cuts (~1 s, bitrate down to ~40%) and the RTT has
                    // not come down by even a fifth: our traffic is not what
                    // is causing it. Accept it as the path's baseline.
                    if self.delay_strikes >= DELAY_STRIKES && s.rtt_us * 5 >= self.delay_rtt_us * 4 {
                        self.rtt_floor_us = s.rtt_us;
                        self.rtt_floor_at_us = s.now_us;
                        self.delay_strikes = 0;
                        let after = self.current();
                        return (after != before).then_some(after);
                    }
                }
                if self.bps > self.cfg.min_bps {
                    // A backlog is unambiguous; cut harder than for stray loss.
                    let factor = if backlogged { 0.6 } else { 0.75 };
                    self.bps = ((self.bps as f64 * factor) as u32).max(self.cfg.min_bps);
                    self.floor_strikes = 0;
                } else {
                    self.floor_strikes += 1;
                    if self.floor_strikes >= 2 && self.fps > self.cfg.min_fps {
                        self.fps = (self.fps / 2).max(self.cfg.min_fps);
                        self.floor_strikes = 0;
                    }
                }
            }
        } else {
            if self.calm_since_us == 0 {
                self.calm_since_us = s.now_us;
            }
            // Give frame rate back first once things have been calm for a while.
            if self.fps < self.cfg.max_fps && s.now_us - self.calm_since_us > 2_000_000 {
                self.fps = (self.fps * 2).min(self.cfg.max_fps);
                self.calm_since_us = s.now_us;
            }
            // Only probe upward while actually using the budget; otherwise we
            // would "learn" that an idle link can carry any rate.
            let sent_bps = s.sent_bytes.saturating_mul(8).saturating_mul(1_000_000) / interval_us;
            let using_budget = sent_bps * 2 >= self.bps as u64;
            let since_decrease = s.now_us.saturating_sub(self.last_decrease_us);
            if using_budget
                && self.bps < self.cfg.max_bps
                && s.now_us.saturating_sub(self.last_increase_us) >= INCREASE_EVERY_US
                && (self.last_decrease_us == 0 || since_decrease >= 1_000_000)
            {
                self.last_increase_us = s.now_us;
                let factor = if self.probing { 1.25 } else { 1.05 };
                self.bps = ((self.bps as f64 * factor) as u32).min(self.cfg.max_bps);
            }
        }

        let after = self.current();
        (after != before).then_some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RateConfig {
        RateConfig { min_bps: 500_000, max_bps: 20_000_000, start_bps: 6_000_000, max_fps: 60, min_fps: 15 }
    }

    /// A healthy interval in which the encoder used its whole budget.
    fn healthy(rc: &RateController, now_us: u64) -> Sample {
        Sample { now_us, rtt_us: 2_000, sent_packets: 500, sent_bytes: rc.current().bitrate_bps as u64 / 80, ..Default::default() }
    }

    #[test]
    fn ramps_up_on_a_clean_link_and_stops_at_max() {
        let mut rc = RateController::new(cfg());
        let mut now = 1_000_000;
        for _ in 0..200 {
            let s = healthy(&rc, now);
            rc.update(&s);
            now += 100_000;
        }
        assert_eq!(rc.current(), Decision { bitrate_bps: 20_000_000, fps: 60 });
    }

    #[test]
    fn idle_stream_does_not_probe_upward() {
        let mut rc = RateController::new(cfg());
        let mut now = 1_000_000;
        for _ in 0..100 {
            // Static screen: almost nothing sent.
            rc.update(&Sample { now_us: now, rtt_us: 2_000, sent_packets: 5, sent_bytes: 300, ..Default::default() });
            now += 100_000;
        }
        assert_eq!(rc.current().bitrate_bps, 6_000_000);
    }

    #[test]
    fn backlog_cuts_hard_and_recovery_is_gradual() {
        let mut rc = RateController::new(cfg());
        let mut now = 1_000_000;
        let s = Sample { backlog_bytes: 400_000, ..healthy(&rc, now) };
        assert_eq!(rc.update(&s).unwrap().bitrate_bps, 3_600_000);
        // A second signal inside the hold window does not cut again.
        now += 100_000;
        let s = Sample { backlog_bytes: 400_000, ..healthy(&rc, now) };
        assert_eq!(rc.update(&s), None);
        // After the hold it does.
        now += 300_000;
        let s = Sample { backlog_bytes: 400_000, ..healthy(&rc, now) };
        assert_eq!(rc.update(&s).unwrap().bitrate_bps, 2_160_000);

        // Clean again: no increase for a second, then +5% steps (not the 25% of start-up).
        let mut increases = Vec::new();
        for _ in 0..25 {
            now += 100_000;
            let s = healthy(&rc, now);
            if let Some(d) = rc.update(&s) {
                increases.push((now, d.bitrate_bps));
            }
        }
        let first = increases.first().unwrap();
        assert!(first.0 >= 1_400_000 + 1_000_000, "held for 1 s after the last cut, first increase at {}", first.0);
        assert_eq!(first.1, 2_268_000);
    }

    #[test]
    fn loss_and_delay_are_congestion_signals() {
        let mut rc = RateController::new(cfg());
        let s = Sample { lost_packets: 30, ..healthy(&rc, 1_000_000) };
        assert_eq!(rc.update(&s).unwrap().bitrate_bps, 4_500_000, "6% loss");

        let mut rc = RateController::new(cfg());
        rc.update(&healthy(&rc, 1_000_000)); // establishes a 2 ms RTT floor
        let base = rc.current().bitrate_bps;
        let s = Sample { rtt_us: 40_000, ..healthy(&rc, 1_100_000) };
        assert!(rc.update(&s).unwrap().bitrate_bps < base, "RTT 20x its floor");

        // A little loss is tolerated (Wi-Fi), as is too few packets to judge.
        let mut rc = RateController::new(cfg());
        let s = Sample { lost_packets: 5, ..healthy(&rc, 1_000_000) };
        assert!(rc.update(&s).unwrap().bitrate_bps > 6_000_000, "1% loss keeps probing");
        let mut rc = RateController::new(cfg());
        let s = Sample { now_us: 1_000_000, rtt_us: 2_000, sent_packets: 4, lost_packets: 2, ..Default::default() };
        assert_eq!(rc.update(&s), None);
    }

    #[test]
    fn frame_rate_drops_at_the_bitrate_floor_and_comes_back() {
        let mut rc = RateController::new(RateConfig { start_bps: 500_000, ..cfg() });
        let mut now = 1_000_000;
        let mut seen_fps = vec![60];
        for _ in 0..40 {
            let s = Sample { backlog_bytes: 1_000_000, ..healthy(&rc, now) };
            if let Some(d) = rc.update(&s) {
                assert_eq!(d.bitrate_bps, 500_000);
                seen_fps.push(d.fps);
            }
            now += 100_000;
        }
        assert_eq!(seen_fps, vec![60, 30, 15], "halves, never below the minimum");

        for _ in 0..100 {
            let s = healthy(&rc, now);
            rc.update(&s);
            now += 100_000;
        }
        assert_eq!(rc.current().fps, 60);
        assert!(rc.current().bitrate_bps > 500_000);
    }

    #[test]
    fn oversized_frame_halves_immediately_even_inside_the_hold() {
        let mut rc = RateController::new(cfg());
        let s = Sample { backlog_bytes: 400_000, ..healthy(&rc, 1_000_000) };
        rc.update(&s); // 6.0 -> 3.6 Mbps, starts the hold-off
        assert_eq!(rc.frame_too_large(1_050_000).unwrap().bitrate_bps, 1_800_000);
        assert_eq!(rc.frame_too_large(1_060_000).unwrap().bitrate_bps, 900_000);
        assert_eq!(rc.frame_too_large(1_070_000).unwrap().bitrate_bps, 500_000, "clamped to the floor");
        assert_eq!(rc.frame_too_large(1_080_000), None);
    }

    #[test]
    fn rtt_floor_adapts_to_a_slower_route() {
        let mut rc = RateController::new(cfg());
        let mut now = 1_000_000;
        rc.update(&healthy(&rc, now));
        // The path changes: RTT is now a steady 30 ms. That looks like
        // congestion at first, so the bitrate is cut...
        now += 100_000;
        let s = Sample { rtt_us: 30_000, ..healthy(&rc, now) };
        assert!(rc.update(&s).is_some());
        let first_cut = rc.current().bitrate_bps;
        // ...but cutting does not bring the RTT down, so within about a second
        // 30 ms is accepted as the new baseline and the cuts stop.
        let mut lowest = first_cut;
        for _ in 0..30 {
            now += 100_000;
            let s = Sample { rtt_us: 30_000, ..healthy(&rc, now) };
            rc.update(&s);
            lowest = lowest.min(rc.current().bitrate_bps);
        }
        assert!(lowest >= first_cut * 9 / 20, "cut at most twice more before re-baselining (lowest {lowest}, first cut {first_cut})");
        assert_eq!(rc.current().fps, 60, "never fell back to lowering the frame rate");
        // From there it climbs all the way back.
        for _ in 0..200 {
            now += 100_000;
            let s = Sample { rtt_us: 30_000, ..healthy(&rc, now) };
            rc.update(&s);
        }
        assert_eq!(rc.current().bitrate_bps, 20_000_000);
    }

    /// Delay that *does* respond to cutting is real congestion: keep cutting.
    #[test]
    fn self_inflicted_delay_is_not_rebaselined() {
        let mut rc = RateController::new(cfg());
        let mut now = 1_000_000;
        rc.update(&healthy(&rc, now)); // 2 ms floor
        // RTT is high but falls as we back off: a queue we are filling.
        for rtt in [60_000u64, 60_000, 60_000, 40_000, 40_000, 40_000, 26_000, 26_000, 26_000, 18_000, 18_000, 18_000] {
            now += 100_000;
            let s = Sample { rtt_us: rtt, ..healthy(&rc, now) };
            rc.update(&s);
        }
        // Still treated as congested at 18 ms (9x the 2 ms floor): had the
        // floor been reset to one of those RTTs, the bitrate would be rising.
        let before = rc.current().bitrate_bps;
        now += 400_000;
        let s = Sample { rtt_us: 18_000, ..healthy(&rc, now) };
        rc.update(&s);
        assert!(rc.current().bitrate_bps < before, "an 18 ms RTT against a 2 ms floor still cuts");
    }
}

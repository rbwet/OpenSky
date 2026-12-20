//! Monotonic microsecond clock used for every pipeline timestamp.
//!
//! Host and client each stamp events on their *own* clock; the client estimates
//! the offset between the two with ping/pong ([`OffsetEstimator`]) so latency can
//! be computed across machines.

/// Monotonic time in microseconds.
///
/// On macOS this is `CLOCK_UPTIME_RAW`, the same timeline as `mach_absolute_time`
/// and the CoreMedia host clock that ScreenCaptureKit stamps frames with, so
/// capture timestamps and `now_us()` are directly comparable on the host.
#[cfg(target_os = "macos")]
pub fn now_us() -> u64 {
    extern "C" {
        fn clock_gettime_nsec_np(clock_id: libc::clockid_t) -> u64;
    }
    // SAFETY: plain libc call with a valid clock id.
    unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) / 1_000 }
}

#[cfg(not(target_os = "macos"))]
pub fn now_us() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    // Offset by one second so 0 never appears as a valid timestamp.
    START.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1_000_000
}

/// NTP-style clock offset estimator fed by ping/pong round trips.
///
/// `offset = host_clock - client_clock`. The sample with the smallest round-trip
/// time in the recent window is the most trustworthy (least queueing), so that is
/// the one we keep.
#[derive(Debug, Clone)]
pub struct OffsetEstimator {
    samples: std::collections::VecDeque<(u64, i64)>, // (rtt_us, offset_us)
    window: usize,
}

impl Default for OffsetEstimator {
    fn default() -> Self {
        Self::new(32)
    }
}

impl OffsetEstimator {
    pub fn new(window: usize) -> Self {
        Self { samples: Default::default(), window: window.max(1) }
    }

    /// Records one round trip: `client_send_us` and `client_recv_us` on the client
    /// clock, `host_us` on the host clock when it answered.
    pub fn add_sample(&mut self, client_send_us: u64, host_us: u64, client_recv_us: u64) {
        let rtt = client_recv_us.saturating_sub(client_send_us);
        let midpoint = client_send_us + rtt / 2;
        let offset = host_us as i64 - midpoint as i64;
        if self.samples.len() == self.window {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt, offset));
    }

    /// Best estimate of `host_clock - client_clock`, in microseconds.
    pub fn offset_us(&self) -> Option<i64> {
        self.samples.iter().min_by_key(|(rtt, _)| *rtt).map(|(_, off)| *off)
    }

    /// Smallest round-trip time seen in the window.
    pub fn min_rtt_us(&self) -> Option<u64> {
        self.samples.iter().map(|(rtt, _)| *rtt).min()
    }

    /// Converts a host-clock timestamp to the client clock.
    pub fn host_to_client(&self, host_us: u64) -> Option<u64> {
        self.offset_us().map(|off| (host_us as i64 - off).max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_monotonic() {
        let a = now_us();
        let b = now_us();
        assert!(b >= a);
        assert!(a > 0);
    }

    #[test]
    fn offset_prefers_lowest_rtt() {
        let mut est = OffsetEstimator::new(8);
        // Host clock runs 1_000_000us ahead. Noisy sample: rtt 10ms, asymmetric.
        est.add_sample(0, 1_000_000 + 9_000, 10_000);
        // Clean sample: rtt 200us, symmetric.
        est.add_sample(50_000, 1_050_100, 50_200);
        assert_eq!(est.offset_us(), Some(1_000_000));
        assert_eq!(est.min_rtt_us(), Some(200));
        assert_eq!(est.host_to_client(1_050_100), Some(50_100));
    }
}

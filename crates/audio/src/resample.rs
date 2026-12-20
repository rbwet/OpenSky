//! A tiny linear resampler. Speech at 44.1 kHz ↔ 48 kHz does not need better,
//! and a polyphase filter would add group delay we do not want.

pub struct Resampler {
    /// Input samples consumed per output sample.
    step: f64,
    /// Position of the next output sample, in input samples, relative to the
    /// start of the next `push` (may be negative-adjacent via `prev`).
    pos: f64,
    prev: f32,
}

impl Resampler {
    pub fn new(from_hz: u32, to_hz: u32) -> Self {
        Self { step: from_hz as f64 / to_hz.max(1) as f64, pos: 0.0, prev: 0.0 }
    }

    pub fn is_identity(&self) -> bool {
        (self.step - 1.0).abs() < 1e-12
    }

    /// Resamples `input` (mono), appending to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        let n = input.len();
        // Output sample at position p lies between input[p-1] and input[p],
        // where input[-1] is the last sample of the previous block.
        while self.pos < n as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let left = if i == 0 { self.prev } else { input[i - 1] };
            let right = input[i];
            out.push(left + (right - left) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        if let Some(last) = input.last() {
            self.prev = *last;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    #[test]
    fn identity_is_passthrough() {
        let mut r = Resampler::new(48_000, 48_000);
        let mut out = Vec::new();
        r.push(&[0.1, 0.2, 0.3], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn rate_conversion_preserves_duration_across_blocks() {
        for (from, to) in [(44_100u32, 48_000u32), (48_000, 44_100), (96_000, 48_000), (16_000, 48_000)] {
            let mut r = Resampler::new(from, to);
            let mut out = Vec::new();
            // One second of input in uneven blocks.
            let mut fed = 0usize;
            let mut block = 37usize;
            while fed < from as usize {
                let n = block.min(from as usize - fed);
                let input: Vec<f32> = (fed..fed + n).map(|i| (i as f32 * 0.01).sin()).collect();
                r.push(&input, &mut out);
                fed += n;
                block = block * 7 % 211 + 1;
            }
            let diff = (out.len() as i64 - to as i64).abs();
            assert!(diff <= 2, "{from}->{to}: produced {} samples for one second", out.len());
            assert!(out.iter().all(|s| s.abs() <= 1.0001), "linear interpolation never overshoots");
        }
    }

    #[test]
    fn interpolates_a_ramp_exactly() {
        // A linear ramp resampled by linear interpolation is still that ramp.
        let mut r = Resampler::new(24_000, 48_000);
        let input: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        let mut out = Vec::new();
        r.push(&input, &mut out);
        assert_eq!(out.len(), 200);
        for (k, s) in out.iter().enumerate() {
            let expect = k as f32 * 0.5; // starts from prev = 0 at position -1
            assert!((s - expect).abs() < 1e-3, "sample {k}: {s} vs {expect}");
        }
    }
}

//! Microphone passthrough: capture + Opus encode on the client, Opus decode +
//! playback into a (virtual) output device on the host.
//!
//! Everything here is tuned for conversational latency rather than fidelity:
//! mono, 48 kHz, 5 ms Opus frames in restricted-low-delay mode (2.5 ms codec
//! lookahead), small device buffers, and a jitter buffer that prefers dropping
//! audio to letting delay accumulate.

mod capture;
mod jitter;
mod playback;
mod resample;

pub use capture::{MicCapture, MicConfig};
pub use playback::{Playback, PlaybackConfig, PlaybackStats};

use cpal::traits::{DeviceTrait, HostTrait};

/// All OpenSky audio is carried at this rate (Opus's native full-band rate).
pub const SAMPLE_RATE: u32 = 48_000;

/// Opus frame durations we allow, in microseconds.
pub const FRAME_CHOICES_US: [u32; 4] = [2_500, 5_000, 10_000, 20_000];

/// Samples in one mono frame of `frame_us` at [`SAMPLE_RATE`].
pub fn frame_samples(frame_us: u32) -> usize {
    (SAMPLE_RATE as u64 * frame_us as u64 / 1_000_000) as usize
}

pub fn input_device_names() -> Vec<String> {
    cpal::default_host().input_devices().map(|d| d.filter_map(|d| d.name().ok()).collect()).unwrap_or_default()
}

pub fn output_device_names() -> Vec<String> {
    cpal::default_host().output_devices().map(|d| d.filter_map(|d| d.name().ok()).collect()).unwrap_or_default()
}

/// Case-insensitive substring match on device names.
fn name_matches(name: &str, wanted: &str) -> bool {
    name.to_lowercase().contains(&wanted.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_sizes() {
        assert_eq!(frame_samples(2_500), 120);
        assert_eq!(frame_samples(5_000), 240);
        assert_eq!(frame_samples(10_000), 480);
        assert_eq!(frame_samples(20_000), 960);
    }

    #[test]
    fn device_name_matching() {
        assert!(name_matches("BlackHole 2ch", "blackhole"));
        assert!(!name_matches("MacBook Pro Speakers", "blackhole"));
    }

    /// Codec round trip without any audio device: a tone survives Opus at the
    /// low-delay settings we use, and the codec delay is what we claim.
    #[test]
    fn opus_low_delay_roundtrip() {
        let frame = frame_samples(5_000);
        let mut enc = capture::new_encoder(32_000).unwrap();
        assert!(enc.get_lookahead().unwrap() <= 120, "restricted low-delay lookahead is 2.5 ms");
        let mut dec = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono).unwrap();
        let mut out = vec![0f32; frame];
        let mut packet = [0u8; 400];
        let (mut energy_in, mut energy_out) = (0f64, 0f64);
        for f in 0..100 {
            let pcm: Vec<f32> = (0..frame)
                .map(|i| (((f * frame + i) as f32) * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.5)
                .collect();
            let n = enc.encode_float(&pcm, &mut packet).unwrap();
            assert!(n > 0 && n < 200, "a 5 ms packet at 32 kbps is tiny, got {n} bytes");
            assert_eq!(dec.decode_float(&packet[..n], &mut out, false).unwrap(), frame);
            if f >= 10 {
                energy_in += pcm.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
                energy_out += out.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
            }
        }
        let ratio = energy_out / energy_in;
        assert!((0.7..1.3).contains(&ratio), "tone energy preserved, ratio {ratio:.2}");
    }
}

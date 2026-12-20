//! Microphone capture → Opus packets.

use crate::resample::Resampler;
use crate::{frame_samples, name_matches, FRAME_CHOICES_US, SAMPLE_RATE};
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use opensky_protocol::clock::now_us;
use std::sync::mpsc;
use std::thread::JoinHandle;

#[derive(Debug, Clone)]
pub struct MicConfig {
    /// Substring of the input device name; `None` uses the system default.
    pub device: Option<String>,
    /// Opus frame duration; one of [`FRAME_CHOICES_US`].
    pub frame_us: u32,
    pub bitrate_bps: i32,
    /// Requested hardware buffer, in frames at the device rate.
    pub device_buffer_frames: u32,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self { device: None, frame_us: 5_000, bitrate_bps: 32_000, device_buffer_frames: 128 }
    }
}

pub(crate) fn new_encoder(bitrate_bps: i32) -> Result<opus::Encoder> {
    let mut enc = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, opus::Application::LowDelay)
        .context("creating Opus encoder")?;
    enc.set_bitrate(opus::Bitrate::Bits(bitrate_bps)).context("setting Opus bitrate")?;
    // Mild loss resilience; real FEC would need the next packet (i.e. delay).
    let _ = enc.set_packet_loss_perc(5);
    Ok(enc)
}

/// A running microphone capture. Stops when dropped.
pub struct MicCapture {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    device_name: String,
    device_rate: u32,
}

impl MicCapture {
    /// Starts capturing. `on_packet(opus_bytes, capture_us)` runs on the audio
    /// thread once per Opus frame; `capture_us` is the (estimated) capture time
    /// of the frame's first sample on this machine's clock.
    pub fn start(config: MicConfig, on_packet: impl FnMut(&[u8], u64) + Send + 'static) -> Result<Self> {
        if !FRAME_CHOICES_US.contains(&config.frame_us) {
            bail!("unsupported Opus frame duration {} us (allowed: {:?})", config.frame_us, FRAME_CHOICES_US);
        }
        // cpal streams are not Send, so the stream lives on its own thread.
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(String, u32)>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new().name("opensky-mic".into()).spawn(move || {
            let stream = match build_stream(&config, on_packet) {
                Ok((stream, name, rate)) => {
                    let _ = ready_tx.send(Ok((name, rate)));
                    stream
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = stop_rx.recv(); // until MicCapture is dropped
            drop(stream);
        })?;
        let (device_name, device_rate) = ready_rx
            .recv()
            .map_err(|_| anyhow!("audio thread exited before the microphone started"))??;
        Ok(Self { stop: Some(stop_tx), thread: Some(thread), device_name, device_rate })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn build_stream(
    config: &MicConfig,
    mut on_packet: impl FnMut(&[u8], u64) + Send + 'static,
) -> Result<(cpal::Stream, String, u32)> {
    let host = cpal::default_host();
    let device = match &config.device {
        Some(wanted) => host
            .input_devices()
            .context("listing input devices")?
            .find(|d| d.name().map(|n| name_matches(&n, wanted)).unwrap_or(false))
            .ok_or_else(|| anyhow!("no input device matching {wanted:?} (available: {:?})", crate::input_device_names()))?,
        None => host.default_input_device().ok_or_else(|| anyhow!("no default input device"))?,
    };
    let name = device.name().unwrap_or_else(|_| "unknown".into());

    // Prefer 48 kHz if the device offers it, so no resampling is needed.
    let supported: Vec<_> = device.supported_input_configs().context("querying microphone formats")?.collect();
    let pick = supported
        .iter()
        .filter(|c| c.sample_format() == cpal::SampleFormat::F32)
        .find(|c| c.min_sample_rate().0 <= SAMPLE_RATE && c.max_sample_rate().0 >= SAMPLE_RATE)
        .map(|c| (*c).with_sample_rate(cpal::SampleRate(SAMPLE_RATE)));
    let supported_config = match pick {
        Some(c) => c,
        None => device.default_input_config().context("no usable microphone format")?,
    };
    if supported_config.sample_format() != cpal::SampleFormat::F32 {
        bail!("microphone {name:?} does not offer 32-bit float samples ({:?})", supported_config.sample_format());
    }
    let device_rate = supported_config.sample_rate().0;
    let channels = supported_config.channels() as usize;

    let frame = frame_samples(config.frame_us);
    let mut encoder = new_encoder(config.bitrate_bps)?;
    let mut resampler = Resampler::new(device_rate, SAMPLE_RATE);
    let mut mono: Vec<f32> = Vec::with_capacity(4096);
    let mut pending: Vec<f32> = Vec::with_capacity(frame * 8);
    let mut packet = vec![0u8; 1500];

    let data_cb = move |input: &[f32], _: &cpal::InputCallbackInfo| {
        let now = now_us();
        mono.clear();
        if channels <= 1 {
            mono.extend_from_slice(input);
        } else {
            mono.extend(input.chunks_exact(channels).map(|c| c.iter().sum::<f32>() / channels as f32));
        }
        resampler.push(&mono, &mut pending);

        // `pending` ends at "now"; walk forward from its oldest sample.
        let total = pending.len();
        let mut offset = 0;
        while total - offset >= frame {
            let age_us = (total - offset) as u64 * 1_000_000 / SAMPLE_RATE as u64;
            if let Ok(n) = encoder.encode_float(&pending[offset..offset + frame], &mut packet) {
                on_packet(&packet[..n], now.saturating_sub(age_us));
            }
            offset += frame;
        }
        pending.drain(..offset);
        // Should never accumulate; if the device hands us a huge block, cap the
        // backlog at a few frames rather than carrying stale audio.
        let cap = frame * 4;
        if pending.len() > cap {
            let excess = pending.len() - cap;
            pending.drain(..excess);
        }
    };
    let err_cb = |e| tracing::warn!("microphone stream error: {e}");

    let mut stream_config: cpal::StreamConfig = supported_config.clone().into();
    stream_config.buffer_size = cpal::BufferSize::Fixed(config.device_buffer_frames);
    let stream = device
        .build_input_stream(&stream_config, data_cb, err_cb, None)
        .with_context(|| format!("opening microphone {name:?} with a {}-frame buffer", config.device_buffer_frames))?;
    stream.play().context("starting microphone")?;
    Ok((stream, name, device_rate))
}

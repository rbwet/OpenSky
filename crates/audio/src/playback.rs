//! Opus packets → an output device (normally a virtual one such as BlackHole,
//! whose other end apps on the host select as their microphone).

use crate::jitter::{Counters, JitterReader, PacketDecoder};
use crate::{name_matches, SAMPLE_RATE};
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Debug, Clone)]
pub struct PlaybackConfig {
    /// Substring of the output device name.
    pub device: String,
    /// Audio is held back until this much is buffered, then played. This is
    /// the jitter cushion: lower is less delay, higher survives burstier networks.
    pub target_buffer_us: u32,
    /// If more than this is ever buffered, the excess is discarded so delay
    /// cannot build up (e.g. after a network stall delivers a burst).
    pub max_buffer_us: u32,
    /// Requested hardware buffer, in frames at the device rate.
    pub device_buffer_frames: u32,
    /// Duration of each incoming Opus packet, as announced by the sender.
    /// Packets of any other duration are rejected.
    pub frame_us: u32,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self { device: "BlackHole".into(), target_buffer_us: 10_000, max_buffer_us: 40_000, device_buffer_frames: 128, frame_us: 5_000 }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackStats {
    pub packets: u64,
    /// Packets concealed (lost on the network).
    pub concealed: u64,
    /// Packets ignored because they arrived after their successor.
    pub late: u64,
    /// Device callbacks that found the buffer empty.
    pub underruns: u64,
    /// Samples discarded to bound latency.
    pub trimmed_samples: u64,
    /// Packets ignored because they were not the negotiated format.
    pub rejected: u64,
}

struct Feeder {
    decoder: PacketDecoder,
    producer: rtrb::Producer<f32>,
    out: Vec<f32>,
}

/// A running playback stream. Stops when dropped.
pub struct Playback {
    feeder: Mutex<Feeder>,
    counters: Arc<Counters>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    device_name: String,
    device_rate: u32,
}

impl Playback {
    pub fn start(config: PlaybackConfig) -> Result<Self> {
        let frame_us = config.frame_us;
        let counters = Arc::new(Counters::default());
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(String, u32, rtrb::Producer<f32>)>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let thread_counters = counters.clone();
        // cpal streams are not Send, so the stream lives on its own thread.
        let thread = std::thread::Builder::new().name("opensky-playback".into()).spawn(move || {
            let stream = match build_stream(&config, thread_counters) {
                Ok((stream, name, rate, producer)) => {
                    let _ = ready_tx.send(Ok((name, rate, producer)));
                    stream
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = stop_rx.recv();
            drop(stream);
        })?;
        let (device_name, device_rate, producer) =
            ready_rx.recv().map_err(|_| anyhow!("audio thread exited before playback started"))??;
        if !crate::FRAME_CHOICES_US.contains(&frame_us) {
            bail!("unsupported Opus packet duration {frame_us} us");
        }
        let decoder = PacketDecoder::new(device_rate, frame_us, counters.clone()).context("creating Opus decoder")?;
        Ok(Self {
            feeder: Mutex::new(Feeder { decoder, producer, out: Vec::with_capacity(8192) }),
            counters,
            stop: Some(stop_tx),
            thread: Some(thread),
            device_name,
            device_rate,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }

    pub fn stats(&self) -> PlaybackStats {
        let c = &self.counters;
        PlaybackStats {
            packets: c.packets.load(Ordering::Relaxed),
            concealed: c.concealed.load(Ordering::Relaxed),
            late: c.late.load(Ordering::Relaxed),
            underruns: c.underruns.load(Ordering::Relaxed),
            trimmed_samples: c.trimmed.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
        }
    }

    /// Decodes one Opus packet and queues it for playback. Never blocks on the
    /// audio device (the lock here is only ever taken by packet arrivals).
    pub fn push_packet(&self, seq: u32, packet: &[u8]) {
        let mut guard = self.feeder.lock().unwrap();
        let f = &mut *guard;
        f.out.clear();
        f.decoder.push(seq, packet, &mut f.out);
        // Samples that do not fit are dropped: the reader trims the buffer long
        // before it is full, so this only happens if the device has stalled.
        for s in &f.out {
            if f.producer.push(*s).is_err() {
                break;
            }
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn build_stream(
    config: &PlaybackConfig,
    counters: Arc<Counters>,
) -> Result<(cpal::Stream, String, u32, rtrb::Producer<f32>)> {
    let host = cpal::default_host();
    let device = host
        .output_devices()
        .context("listing output devices")?
        .find(|d| d.name().map(|n| name_matches(&n, &config.device)).unwrap_or(false))
        .ok_or_else(|| {
            anyhow!(
                "no audio output device matching {:?} (available: {:?}). \
                 Install a virtual audio device, e.g. `brew install blackhole-2ch`.",
                config.device,
                crate::output_device_names()
            )
        })?;
    let name = device.name().unwrap_or_else(|_| "unknown".into());

    let supported: Vec<_> = device.supported_output_configs().context("querying output formats")?.collect();
    let pick = supported
        .iter()
        .filter(|c| c.sample_format() == cpal::SampleFormat::F32)
        .find(|c| c.min_sample_rate().0 <= SAMPLE_RATE && c.max_sample_rate().0 >= SAMPLE_RATE)
        .map(|c| (*c).with_sample_rate(cpal::SampleRate(SAMPLE_RATE)));
    let supported_config = match pick {
        Some(c) => c,
        None => device.default_output_config().context("no usable output format")?,
    };
    if supported_config.sample_format() != cpal::SampleFormat::F32 {
        bail!("output device {name:?} does not offer 32-bit float samples");
    }
    let device_rate = supported_config.sample_rate().0;
    let channels = supported_config.channels() as usize;

    let to_samples = |us: u32| (device_rate as u64 * us as u64 / 1_000_000) as usize;
    let target = to_samples(config.target_buffer_us).max(1);
    let max_fill = to_samples(config.max_buffer_us).max(target * 2);
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(JitterReader::capacity_for(max_fill, device_rate));
    let mut reader = JitterReader::new(consumer, target, max_fill, counters);
    let data_cb = move |out: &mut [f32], _: &cpal::OutputCallbackInfo| reader.fill(out, channels);
    let err_cb = |e| tracing::warn!("playback stream error: {e}");

    let mut stream_config: cpal::StreamConfig = supported_config.into();
    stream_config.buffer_size = cpal::BufferSize::Fixed(config.device_buffer_frames);
    let stream = device
        .build_output_stream(&stream_config, data_cb, err_cb, None)
        .with_context(|| format!("opening output device {name:?} with a {}-frame buffer", config.device_buffer_frames))?;
    stream.play().context("starting playback")?;
    Ok((stream, name, device_rate, producer))
}

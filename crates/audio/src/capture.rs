//! Microphone capture → Opus packets.
//!
//! The device callback runs on a real-time audio thread, where allocating,
//! locking or making system calls risks an audible glitch. It therefore does
//! the bare minimum: downmix to mono and push samples into a preallocated
//! lock-free ring. A separate worker thread drains the ring, resamples,
//! encodes and hands packets to the caller (who sends them on the network).

use crate::resample::Resampler;
use crate::{frame_samples, name_matches, FRAME_CHOICES_US, SAMPLE_RATE};
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use opensky_protocol::clock::now_us;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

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

/// How often the worker checks the ring when it is empty. This bounds the
/// latency the hand-off adds (on average half of it).
const WORKER_POLL: Duration = Duration::from_micros(500);
/// If the worker ever finds more than this many packets' worth of audio
/// waiting (it was descheduled, or the network callback stalled), the oldest
/// is discarded: stale speech is worse than a short gap.
const MAX_BACKLOG_FRAMES: usize = 4;

/// The real-time half: downmix and hand off. No allocation, no locks, no syscalls.
struct RtWriter {
    producer: rtrb::Producer<f32>,
    channels: usize,
    overruns: Arc<AtomicU64>,
}

impl RtWriter {
    fn write(&mut self, input: &[f32]) {
        let mut dropped = 0u64;
        if self.channels <= 1 {
            for &sample in input {
                dropped += self.producer.push(sample).is_err() as u64;
            }
        } else {
            let scale = 1.0 / self.channels as f32;
            for frame in input.chunks_exact(self.channels) {
                let mono = frame.iter().sum::<f32>() * scale;
                dropped += self.producer.push(mono).is_err() as u64;
            }
        }
        if dropped > 0 {
            // The worker is not draining (it should never fall 200 ms behind).
            self.overruns.fetch_add(dropped, Ordering::Relaxed);
        }
    }
}

/// The non-real-time half: ring → resample → Opus → `on_packet`.
struct Encoder<F: FnMut(&[u8], u64)> {
    consumer: rtrb::Consumer<f32>,
    resampler: Resampler,
    encoder: opus::Encoder,
    device_rate: u32,
    frame: usize,
    /// Device-rate samples read from the ring this pass.
    scratch: Vec<f32>,
    /// 48 kHz samples not yet making up a whole packet.
    pending: Vec<f32>,
    packet: Vec<u8>,
    on_packet: F,
    discarded: Arc<AtomicU64>,
    /// The audio thread's overrun counter, and its value at the last pump.
    overruns: Arc<AtomicU64>,
    overruns_seen: u64,
    /// Capture time given to the previous packet, to keep timestamps monotonic.
    last_capture_us: u64,
}

impl<F: FnMut(&[u8], u64)> Encoder<F> {
    /// Drains whatever the ring holds. Returns false if it was empty.
    fn pump(&mut self) -> bool {
        let mut available = self.consumer.slots();
        // If the ring overflowed since last time, the audio thread threw away
        // the *newest* samples, so what is in the ring is the oldest part of
        // a long stall — speech from possibly a second ago. None of it may be
        // sent as if it were current: drop it all and start from fresh input.
        let overruns = self.overruns.load(Ordering::Relaxed);
        if overruns != self.overruns_seen {
            self.overruns_seen = overruns;
            if let Ok(chunk) = self.consumer.read_chunk(available) {
                chunk.commit_all();
                self.discarded.fetch_add(available as u64, Ordering::Relaxed);
            }
            self.pending.clear();
            return true;
        }
        if available == 0 {
            return false;
        }
        // Bound the backlog in device samples before doing any work on it.
        let max_backlog = (self.frame * MAX_BACKLOG_FRAMES) as u64 * self.device_rate as u64 / SAMPLE_RATE as u64;
        if available as u64 > max_backlog {
            let excess = available - max_backlog as usize;
            if let Ok(chunk) = self.consumer.read_chunk(excess) {
                chunk.commit_all();
                self.discarded.fetch_add(excess as u64, Ordering::Relaxed);
                available -= excess;
                // The discontinuity also invalidates the partial packet.
                self.pending.clear();
            }
        }
        let now = now_us();
        self.scratch.clear();
        if let Ok(chunk) = self.consumer.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            self.scratch.extend_from_slice(a);
            self.scratch.extend_from_slice(b);
            chunk.commit_all();
        }
        self.resampler.push(&self.scratch, &mut self.pending);

        // `pending` ends at (about) "now"; walk forward from its oldest sample.
        let total = self.pending.len();
        let mut offset = 0;
        while total - offset >= self.frame {
            let age_us = (total - offset) as u64 * 1_000_000 / SAMPLE_RATE as u64;
            // Estimated from "now", which jitters with scheduling; never let a
            // packet appear to have been captured before its predecessor.
            let capture_us = now.saturating_sub(age_us).max(self.last_capture_us + 1);
            self.last_capture_us = capture_us;
            if let Ok(n) = self.encoder.encode_float(&self.pending[offset..offset + self.frame], &mut self.packet) {
                (self.on_packet)(&self.packet[..n], capture_us);
            }
            offset += self.frame;
        }
        self.pending.drain(..offset);
        true
    }
}

/// A running microphone capture. Stops when dropped.
pub struct MicCapture {
    stop: Arc<AtomicBool>,
    stream_stop: Option<mpsc::Sender<()>>,
    stream_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
    device_name: String,
    device_rate: u32,
    overruns: Arc<AtomicU64>,
    discarded: Arc<AtomicU64>,
}

impl MicCapture {
    /// Starts capturing. `on_packet(opus_bytes, capture_us)` runs on a worker
    /// thread (not the audio thread) once per Opus frame; `capture_us` is the
    /// estimated capture time of the frame's first sample on this machine's clock.
    pub fn start(config: MicConfig, on_packet: impl FnMut(&[u8], u64) + Send + 'static) -> Result<Self> {
        if !FRAME_CHOICES_US.contains(&config.frame_us) {
            bail!("unsupported Opus frame duration {} us (allowed: {:?})", config.frame_us, FRAME_CHOICES_US);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let overruns = Arc::new(AtomicU64::new(0));
        let discarded = Arc::new(AtomicU64::new(0));

        // cpal streams are not Send, so the stream lives on its own thread,
        // which reports back what it opened and hands over the ring's reader.
        type Ready = Result<(String, u32, rtrb::Consumer<f32>)>;
        let (ready_tx, ready_rx) = mpsc::channel::<Ready>();
        let (stream_stop, stream_stop_rx) = mpsc::channel::<()>();
        let stream_config = config.clone();
        let stream_overruns = overruns.clone();
        let stream_thread = std::thread::Builder::new().name("opensky-mic-device".into()).spawn(move || {
            let stream = match build_stream(&stream_config, stream_overruns) {
                Ok((stream, name, rate, consumer)) => {
                    let _ = ready_tx.send(Ok((name, rate, consumer)));
                    stream
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = stream_stop_rx.recv(); // until MicCapture is dropped
            drop(stream);
        })?;
        let (device_name, device_rate, consumer) = ready_rx
            .recv()
            .map_err(|_| anyhow!("audio thread exited before the microphone started"))??;

        let frame = frame_samples(config.frame_us);
        let mut encoder = Encoder {
            consumer,
            resampler: Resampler::new(device_rate, SAMPLE_RATE),
            encoder: new_encoder(config.bitrate_bps)?,
            device_rate,
            frame,
            scratch: Vec::with_capacity(device_rate as usize / 5),
            pending: Vec::with_capacity(frame * (MAX_BACKLOG_FRAMES + 2)),
            packet: vec![0u8; 1500],
            on_packet,
            discarded: discarded.clone(),
            overruns: overruns.clone(),
            overruns_seen: 0,
            last_capture_us: 0,
        };
        let worker_stop = stop.clone();
        let worker_thread = std::thread::Builder::new().name("opensky-mic-encode".into()).spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                if !encoder.pump() {
                    std::thread::sleep(WORKER_POLL);
                }
            }
        })?;

        Ok(Self {
            stop,
            stream_stop: Some(stream_stop),
            stream_thread: Some(stream_thread),
            worker_thread: Some(worker_thread),
            device_name,
            device_rate,
            overruns,
            discarded,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }

    /// Samples the audio thread could not hand off because the ring was full.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Stale samples the worker discarded to keep the microphone current.
    pub fn discarded(&self) -> u64 {
        self.discarded.load(Ordering::Relaxed)
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        // Stop the device first so nothing more is produced, then the worker.
        self.stream_stop.take();
        if let Some(t) = self.stream_thread.take() {
            let _ = t.join();
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.worker_thread.take() {
            let _ = t.join();
        }
    }
}

fn build_stream(config: &MicConfig, overruns: Arc<AtomicU64>) -> Result<(cpal::Stream, String, u32, rtrb::Consumer<f32>)> {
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

    // 200 ms of mono audio: far more than the worker ever lets accumulate.
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new((device_rate as usize / 5).max(4096));
    let mut writer = RtWriter { producer, channels, overruns };
    let data_cb = move |input: &[f32], _: &cpal::InputCallbackInfo| writer.write(input);
    let err_cb = |e| tracing::warn!("microphone stream error: {e}");

    let mut stream_config: cpal::StreamConfig = supported_config.into();
    stream_config.buffer_size = cpal::BufferSize::Fixed(config.device_buffer_frames);
    let stream = device
        .build_input_stream(&stream_config, data_cb, err_cb, None)
        .with_context(|| format!("opening microphone {name:?} with a {}-frame buffer", config.device_buffer_frames))?;
    stream.play().context("starting microphone")?;
    Ok((stream, name, device_rate, consumer))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packets seen by the consumer: `(byte length, capture time)`.
    type Packets = Arc<std::sync::Mutex<Vec<(usize, u64)>>>;

    /// Both halves of the capture path, wired together without a device.
    struct Rig<F: FnMut(&[u8], u64)> {
        rt: RtWriter,
        enc: Encoder<F>,
        packets: Packets,
        overruns: Arc<AtomicU64>,
        discarded: Arc<AtomicU64>,
    }

    fn pipeline(device_rate: u32, channels: usize, frame_us: u32) -> Rig<impl FnMut(&[u8], u64)> {
        let packets: Packets = Arc::default();
        let sink = packets.clone();
        pipeline_with(device_rate, channels, frame_us, packets, move |p: &[u8], t: u64| sink.lock().unwrap().push((p.len(), t)))
    }

    fn pipeline_with<F: FnMut(&[u8], u64)>(device_rate: u32, channels: usize, frame_us: u32, packets: Packets, on_packet: F) -> Rig<F> {
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new((device_rate as usize / 5).max(4096));
        let overruns = Arc::new(AtomicU64::new(0));
        let discarded = Arc::new(AtomicU64::new(0));
        let enc = Encoder {
            consumer,
            resampler: Resampler::new(device_rate, SAMPLE_RATE),
            encoder: new_encoder(32_000).unwrap(),
            device_rate,
            frame: frame_samples(frame_us),
            scratch: Vec::new(),
            pending: Vec::new(),
            packet: vec![0u8; 1500],
            on_packet,
            discarded: discarded.clone(),
            overruns: overruns.clone(),
            overruns_seen: 0,
            last_capture_us: 0,
        };
        Rig { rt: RtWriter { producer, channels, overruns: overruns.clone() }, enc, packets, overruns, discarded }
    }

    fn tone(n: usize, channels: usize) -> Vec<f32> {
        (0..n).flat_map(|i| std::iter::repeat_n((i as f32 * 0.05).sin() * 0.4, channels)).collect()
    }

    #[test]
    fn one_packet_per_frame_of_audio() {
        let Rig { mut rt, mut enc, packets, overruns, discarded } = pipeline(48_000, 1, 5_000);
        assert!(!enc.pump(), "nothing captured yet");
        // The device delivers 128-sample blocks; the worker drains after each.
        let audio = tone(48_000 / 4, 1); // 250 ms
        for block in audio.chunks(128) {
            rt.write(block);
            enc.pump();
        }
        let packets = packets.lock().unwrap();
        assert_eq!(packets.len(), 50, "250 ms of audio is exactly fifty 5 ms packets");
        assert!(packets.iter().all(|(len, _)| *len > 0 && *len < 200));
        assert!(packets.windows(2).all(|w| w[1].1 > w[0].1), "capture timestamps strictly increase");
        assert_eq!(overruns.load(Ordering::Relaxed) + discarded.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stereo_is_downmixed_and_other_rates_resampled() {
        // 44.1 kHz stereo device, 10 ms packets, one second of audio.
        let Rig { mut rt, mut enc, packets, .. } = pipeline(44_100, 2, 10_000);
        for block in tone(44_100, 2).chunks(256 * 2) {
            rt.write(block);
            enc.pump();
        }
        let n = packets.lock().unwrap().len();
        assert!((98..=100).contains(&n), "one second is ~100 packets of 10 ms, got {n}");
    }

    /// If the worker is held up, it must not then send a pile of stale audio.
    #[test]
    fn a_stalled_worker_discards_stale_audio_instead_of_sending_it() {
        let Rig { mut rt, mut enc, packets, overruns, discarded } = pipeline(48_000, 1, 5_000);
        // 150 ms arrives while the worker is not running.
        rt.write(&tone(48_000 * 150 / 1000, 1));
        enc.pump();
        let sent = packets.lock().unwrap().len();
        assert_eq!(sent, MAX_BACKLOG_FRAMES, "only the newest {MAX_BACKLOG_FRAMES} packets' worth is sent");
        assert_eq!(discarded.load(Ordering::Relaxed), (48_000 * 150 / 1000 - 240 * MAX_BACKLOG_FRAMES) as u64);
        assert_eq!(overruns.load(Ordering::Relaxed), 0);

    }

    /// A stall longer than the ring can hold. The audio thread drops what does
    /// not fit (it must never block) — which means the ring is left holding
    /// the *start* of the stall. That audio is stale and must not be sent;
    /// transmission resumes with what is captured afterwards.
    #[test]
    fn after_an_overrun_only_fresh_audio_is_sent() {
        // Capture the encoded payloads themselves, to tell loud from quiet.
        let payloads: Arc<std::sync::Mutex<Vec<Vec<u8>>>> = Arc::default();
        let sink = payloads.clone();
        let Rig { mut rt, mut enc, overruns, discarded, .. } =
            pipeline_with(48_000, 1, 5_000, Packets::default(), move |p: &[u8], _t: u64| sink.lock().unwrap().push(p.to_vec()));
        let mean_level = |payloads: &[Vec<u8>]| -> f32 {
            let mut dec = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono).unwrap();
            let mut pcm = vec![0f32; 240];
            let mut sum = 0f32;
            for p in payloads {
                let n = dec.decode_float(p, &mut pcm, false).unwrap();
                sum += pcm[..n].iter().map(|s| s.abs()).sum::<f32>() / n as f32;
            }
            sum / payloads.len().max(1) as f32
        };

        // One second of LOUD audio arrives while the worker is stalled. Only
        // the first 200 ms fits in the ring; the rest is dropped at the source.
        let loud: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.3).sin() * 0.9).collect();
        rt.write(&loud);
        assert!(overruns.load(Ordering::Relaxed) > 30_000, "the ring overflowed");
        // The worker wakes up. Everything in the ring is from the start of the
        // stall — up to a second old — and none of it is sent.
        assert!(enc.pump());
        assert!(payloads.lock().unwrap().is_empty(), "stale audio from before the overrun must not be transmitted");
        assert!(discarded.load(Ordering::Relaxed) >= 9_000);

        // Now QUIET audio is captured and drained normally: that is what goes out.
        let quiet: Vec<f32> = (0..4_800).map(|i| (i as f32 * 0.3).sin() * 0.05).collect();
        for block in quiet.chunks(128) {
            rt.write(block);
            enc.pump();
        }
        let sent = payloads.lock().unwrap().clone();
        assert!(sent.len() >= 15, "transmission resumed ({} packets)", sent.len());
        let level = mean_level(&sent);
        assert!(level < 0.1, "what was sent is the fresh, quiet audio (mean level {level:.3}), not the loud stale audio");
    }
}

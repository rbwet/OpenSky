//! The two halves of mic playback that do not touch an audio device, so they
//! can be tested without one:
//!
//! * [`PacketDecoder`] — Opus packets (with sequence numbers) → PCM, concealing
//!   short losses and discarding late packets.
//! * [`JitterReader`] — the device-callback side of the ring buffer: a small
//!   cushion against network jitter that refuses to let delay accumulate.

use crate::resample::Resampler;
use crate::SAMPLE_RATE;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Counters {
    pub packets: AtomicU64,
    pub concealed: AtomicU64,
    pub late: AtomicU64,
    pub underruns: AtomicU64,
    pub trimmed: AtomicU64,
    pub rejected: AtomicU64,
}

/// Longest gap (in packets) that is concealed. Beyond this the buffer has
/// drained anyway, so playback just resumes.
const MAX_CONCEALED: u32 = 3;

pub(crate) struct PacketDecoder {
    decoder: opus::Decoder,
    resampler: Resampler,
    last_seq: Option<u32>,
    /// Samples (at 48 kHz) in one packet of the negotiated duration: what a
    /// valid packet must decode to, and how much one lost packet is worth.
    frame: usize,
    pcm: Vec<f32>,
    counters: Arc<Counters>,
}

impl PacketDecoder {
    /// `frame_us` is the packet duration the sender announced.
    pub fn new(device_rate: u32, frame_us: u32, counters: Arc<Counters>) -> Result<Self, opus::Error> {
        let frame = crate::frame_samples(frame_us).max(1);
        Ok(Self {
            decoder: opus::Decoder::new(SAMPLE_RATE, opus::Channels::Mono)?,
            resampler: Resampler::new(SAMPLE_RATE, device_rate),
            last_seq: None,
            frame,
            pcm: vec![0.0; frame],
            counters,
        })
    }

    /// Whether `packet` is a structurally valid mono Opus packet of exactly
    /// the negotiated duration.
    fn is_expected(&self, packet: &[u8]) -> bool {
        !packet.is_empty()
            && opus::packet::parse(packet).is_ok()
            && opus::packet::get_nb_channels(packet).is_ok_and(|c| c == opus::Channels::Mono)
            && opus::packet::get_nb_samples(packet, SAMPLE_RATE).is_ok_and(|n| n == self.frame)
    }

    /// Synthesises one packet's worth of audio in place of a missing one.
    fn conceal_one(&mut self, out: &mut Vec<f32>) {
        // Opus synthesises as many samples as the buffer it is given, so the
        // buffer is exactly one packet long (`pcm` is sized to the negotiated
        // duration). Anything more would be invented audio pushing everything
        // after it later.
        if let Ok(n) = self.decoder.decode_float(&[], &mut self.pcm, false) {
            self.resampler.push(&self.pcm[..n], out);
            self.counters.concealed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Decodes `packet` (sequence number `seq`), appending device-rate mono
    /// samples to `out`. Late or duplicate packets produce nothing.
    pub fn push(&mut self, seq: u32, packet: &[u8], out: &mut Vec<f32>) {
        // Anything that is not what was negotiated is ignored outright: it is
        // either corrupt or from a peer that is not following the protocol,
        // and must not move the sequence or the decoder state.
        if !self.is_expected(packet) {
            self.counters.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(last) = self.last_seq {
            let gap = seq.wrapping_sub(last) as i32;
            if gap <= 0 {
                self.counters.late.fetch_add(1, Ordering::Relaxed);
                return;
            }
            // Conceal a short loss so the waveform stays continuous.
            let missing = (gap - 1) as u32;
            if (1..=MAX_CONCEALED).contains(&missing) {
                for _ in 0..missing {
                    self.conceal_one(out);
                }
            }
        }
        // Whatever happens next, every position up to and including `seq` has
        // now been accounted for exactly once (played or concealed), so a
        // later packet can never cause the same gap to be concealed again.
        self.last_seq = Some(seq);
        match self.decoder.decode_float(packet, &mut self.pcm, false) {
            Ok(n) => {
                self.resampler.push(&self.pcm[..n], out);
                self.counters.packets.fetch_add(1, Ordering::Relaxed);
            }
            // It looked right but would not decode: fill its slot like any
            // other lost packet, so the timeline does not shift.
            Err(e) => {
                tracing::debug!("concealing an undecodable audio packet: {e}");
                self.conceal_one(out);
            }
        }
    }
}

/// The reading side of the jitter buffer, run inside the device callback.
/// Lock-free and allocation-free.
pub(crate) struct JitterReader {
    consumer: rtrb::Consumer<f32>,
    /// Playback (re)starts once this many samples are buffered.
    target: usize,
    /// Above this, the excess over `target` is discarded.
    max_fill: usize,
    primed: bool,
    counters: Arc<Counters>,
}

impl JitterReader {
    pub fn new(consumer: rtrb::Consumer<f32>, target: usize, max_fill: usize, counters: Arc<Counters>) -> Self {
        let target = target.max(1);
        Self { consumer, target, max_fill: max_fill.max(target * 2), primed: false, counters }
    }

    /// Ring capacity that comfortably exceeds `max_fill` for a device at `rate`.
    pub fn capacity_for(max_fill: usize, rate: u32) -> usize {
        max_fill * 4 + rate as usize / 10
    }

    /// Fills one device buffer of interleaved `channels`-channel frames. Mono
    /// audio is written to every channel; silence when there is nothing to play.
    pub fn fill(&mut self, out: &mut [f32], channels: usize) {
        let mut available = self.consumer.slots();
        if available > self.max_fill {
            // A burst arrived (e.g. after a network stall). Playing it all
            // would add its length to the delay for good, so drop the oldest.
            let excess = available - self.target;
            if let Ok(chunk) = self.consumer.read_chunk(excess) {
                chunk.commit_all();
                self.counters.trimmed.fetch_add(excess as u64, Ordering::Relaxed);
                available -= excess;
            }
        }
        if !self.primed && available >= self.target {
            self.primed = true;
        }
        let mut starved = false;
        for frame in out.chunks_mut(channels.max(1)) {
            let sample = if self.primed {
                match self.consumer.pop() {
                    Ok(s) => s,
                    Err(_) => {
                        starved = true;
                        0.0
                    }
                }
            } else {
                0.0
            };
            frame.fill(sample);
        }
        if starved {
            // Ran dry: go quiet until the cushion has rebuilt, instead of
            // stuttering on every packet arrival.
            self.primed = false;
            self.counters.underruns.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capture, frame_samples};

    fn counters() -> Arc<Counters> {
        Arc::new(Counters::default())
    }

    fn reader(target: usize, max_fill: usize) -> (rtrb::Producer<f32>, JitterReader, Arc<Counters>) {
        let c = counters();
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(JitterReader::capacity_for(max_fill, 48_000));
        (producer, JitterReader::new(consumer, target, max_fill, c.clone()), c)
    }

    fn push(p: &mut rtrb::Producer<f32>, n: usize, value: f32) {
        for _ in 0..n {
            p.push(value).unwrap();
        }
    }

    #[test]
    fn stays_silent_until_the_cushion_is_built() {
        let (mut p, mut r, c) = reader(480, 1920);
        let mut out = [9.0f32; 128];
        r.fill(&mut out, 1);
        assert!(out.iter().all(|s| *s == 0.0), "nothing buffered: silence");

        push(&mut p, 400, 0.5);
        r.fill(&mut out, 1);
        assert!(out.iter().all(|s| *s == 0.0), "below the target: still silence, and nothing consumed");
        assert_eq!(c.underruns.load(Ordering::Relaxed), 0, "waiting to start is not an underrun");

        push(&mut p, 80, 0.5); // 480 buffered = target
        r.fill(&mut out, 1);
        assert!(out.iter().all(|s| *s == 0.5), "playback starts once the target is reached");
    }

    #[test]
    fn underrun_goes_quiet_and_reprimes() {
        let (mut p, mut r, c) = reader(240, 960);
        push(&mut p, 300, 0.25);
        let mut out = [0.0f32; 256];
        r.fill(&mut out, 1);
        assert!(out.iter().all(|s| *s == 0.25));
        // Only 44 samples left for a 256-sample callback.
        r.fill(&mut out, 1);
        assert_eq!(out.iter().filter(|s| **s == 0.25).count(), 44);
        assert!(out[44..].iter().all(|s| *s == 0.0), "the rest is silence, not garbage");
        assert_eq!(c.underruns.load(Ordering::Relaxed), 1);

        // A trickle below the target does not restart playback (no stutter)...
        push(&mut p, 100, 0.75);
        r.fill(&mut out, 1);
        assert!(out.iter().all(|s| *s == 0.0));
        // ...a rebuilt cushion does.
        push(&mut p, 140, 0.75);
        r.fill(&mut out, 1);
        assert_eq!(out.iter().filter(|s| **s == 0.75).count(), 240);
        assert_eq!(c.underruns.load(Ordering::Relaxed), 2, "ran dry again at the end of that buffer");
    }

    #[test]
    fn a_burst_is_trimmed_so_delay_cannot_build() {
        let (mut p, mut r, c) = reader(480, 1920);
        // 100 ms arrives at once (4800 samples) after a stall.
        push(&mut p, 4000, 0.1);
        push(&mut p, 800, 0.9); // the newest audio
        let mut out = [0.0f32; 128];
        r.fill(&mut out, 1);
        // Everything but the newest `target` samples was discarded.
        assert_eq!(c.trimmed.load(Ordering::Relaxed), 4800 - 480);
        assert!(out.iter().all(|s| *s == 0.9), "playback continues from the newest audio");
        // Buffered delay is now bounded by the target, not by the burst.
        let mut rest = vec![0.0f32; 4800];
        r.fill(&mut rest, 1);
        assert_eq!(rest.iter().filter(|s| **s == 0.9).count(), 480 - 128);
    }

    #[test]
    fn normal_fill_levels_are_left_alone() {
        let (mut p, mut r, c) = reader(480, 1920);
        push(&mut p, 1900, 0.3); // just under max_fill
        let mut out = [0.0f32; 128];
        r.fill(&mut out, 1);
        assert_eq!(c.trimmed.load(Ordering::Relaxed), 0);
        assert!(out.iter().all(|s| *s == 0.3));
    }

    #[test]
    fn mono_is_written_to_every_channel() {
        let (mut p, mut r, _) = reader(4, 16);
        for i in 0..8 {
            p.push(i as f32).unwrap();
        }
        let mut out = [-1.0f32; 12]; // 6 stereo frames
        r.fill(&mut out, 2);
        assert_eq!(out, [0.0, 0.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0, 5.0, 5.0]);
        // Zero channels must not panic or loop forever.
        r.fill(&mut out, 0);
    }

    fn encode_tone(frames: usize, frame: usize) -> Vec<Vec<u8>> {
        let mut enc = capture::new_encoder(32_000).unwrap();
        let mut buf = [0u8; 400];
        (0..frames)
            .map(|f| {
                let pcm: Vec<f32> = (0..frame)
                    .map(|i| (((f * frame + i) as f32) * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.5)
                    .collect();
                let n = enc.encode_float(&pcm, &mut buf).unwrap();
                buf[..n].to_vec()
            })
            .collect()
    }

    #[test]
    fn packets_decode_to_exactly_their_duration() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(20, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        for (seq, p) in packets.iter().enumerate() {
            dec.push(seq as u32, p, &mut out);
        }
        assert_eq!(out.len(), 20 * frame);
        assert_eq!(c.packets.load(Ordering::Relaxed), 20);
        assert_eq!(c.concealed.load(Ordering::Relaxed) + c.late.load(Ordering::Relaxed), 0);
        let energy: f32 = out[frame * 5..].iter().map(|s| s * s).sum::<f32>() / (out.len() - frame * 5) as f32;
        assert!((0.08..0.18).contains(&energy), "a 0.5-amplitude tone has mean square 0.125, got {energy}");
    }

    #[test]
    fn short_losses_are_concealed_and_keep_time() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(20, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        for (seq, p) in packets.iter().enumerate() {
            if matches!(seq, 7 | 12 | 13) {
                continue; // lost
            }
            dec.push(seq as u32, p, &mut out);
        }
        // Concealment fills the holes, so the timeline does not shift.
        assert_eq!(out.len(), 20 * frame);
        assert_eq!(c.concealed.load(Ordering::Relaxed), 3);
        assert_eq!(c.packets.load(Ordering::Relaxed), 17);
    }

    /// Every supported packet duration, every concealable gap length: the
    /// output must be exactly as long as the audio it stands in for.
    #[test]
    fn concealment_is_exactly_one_packet_per_lost_packet() {
        for frame_us in crate::FRAME_CHOICES_US {
            let frame = frame_samples(frame_us);
            let packets = encode_tone(12, frame);
            for gap in 1..=3usize {
                let c = counters();
                let mut dec = PacketDecoder::new(SAMPLE_RATE, frame_us, c.clone()).unwrap();
                let mut out = Vec::new();
                // Start just below the wrap so the gap also crosses u32::MAX.
                let base = u32::MAX - 2;
                for i in 0..3u32 {
                    dec.push(base.wrapping_add(i), &packets[i as usize], &mut out);
                }
                let resume = 3 + gap;
                dec.push(base.wrapping_add(resume as u32), &packets[resume], &mut out);
                assert_eq!(out.len(), (4 + gap) * frame, "{frame_us} us packets, {gap} lost");
                assert_eq!(c.concealed.load(Ordering::Relaxed), gap as u64);
                assert_eq!(c.late.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn packets_of_the_wrong_duration_or_shape_are_rejected() {
        let c = counters();
        // The session negotiated 5 ms packets.
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        let five = encode_tone(2, frame_samples(5_000));
        let twenty = encode_tone(1, frame_samples(20_000));
        dec.push(0, &five[0], &mut out);
        dec.push(1, &twenty[0], &mut out); // valid Opus, wrong duration
        dec.push(1, &[], &mut out); // empty payload is not "conceal a packet"
        assert_eq!(out.len(), frame_samples(5_000), "nothing but the one valid packet was played");
        assert_eq!(c.rejected.load(Ordering::Relaxed), 2);
        // Rejected packets did not consume their sequence number.
        dec.push(1, &five[1], &mut out);
        assert_eq!(out.len(), 2 * frame_samples(5_000));
        assert_eq!(c.late.load(Ordering::Relaxed), 0);
    }

    /// A packet is lost, and the next one is corrupt in a way the up-front
    /// checks cannot see. The gap must be concealed exactly once — not once
    /// when the corrupt packet arrives and again when the next good one does.
    #[test]
    fn a_corrupt_packet_after_a_loss_does_not_conceal_the_gap_twice() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(6, frame);
        // Same TOC byte as a real packet (so duration and channels check out),
        // but a body that is not a valid Opus frame.
        let mut corrupt = packets[2].clone();
        for b in corrupt.iter_mut().skip(1) {
            *b = 0xFF;
        }
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        dec.push(0, &packets[0], &mut out);
        // 1 is lost; 2 arrives corrupt; 3 arrives fine.
        dec.push(2, &corrupt, &mut out);
        dec.push(3, &packets[3], &mut out);
        // Positions 0..=3 each produced exactly one packet of audio, whether
        // decoded, concealed (1), or concealed/decoded-as-garbage (2).
        assert_eq!(out.len(), 4 * frame, "four positions, four packets of audio: nothing doubled, nothing dropped");
        assert_eq!(c.late.load(Ordering::Relaxed), 0);
        assert!(out.iter().all(|s| s.is_finite()));
        // And the stream carries on normally.
        dec.push(4, &packets[4], &mut out);
        assert_eq!(out.len(), 5 * frame);
    }

    #[test]
    fn long_gaps_are_not_concealed() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(30, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        dec.push(0, &packets[0], &mut out);
        dec.push(25, &packets[25], &mut out); // 24 packets (120 ms) missing
        assert_eq!(out.len(), 2 * frame, "no 120 ms of invented audio");
        assert_eq!(c.concealed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn late_and_duplicate_packets_are_ignored() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(6, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        for seq in [0u32, 1, 3, 2, 3, 4] {
            dec.push(seq, &packets[seq as usize], &mut out);
        }
        // 0, 1, (2 concealed), 3, [2 late], [3 duplicate], 4
        assert_eq!(out.len(), 5 * frame);
        assert_eq!(c.late.load(Ordering::Relaxed), 2);
        assert_eq!(c.concealed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn garbage_packets_do_not_poison_the_stream() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(4, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        dec.push(0, &packets[0], &mut out);
        // Invalid Opus (bad TOC/length combination); must not panic or advance the sequence.
        dec.push(1, &[0xFF; 3], &mut out);
        dec.push(1, &packets[1], &mut out);
        assert_eq!(out.len(), 2 * frame, "the real packet 1 still plays after the garbage");
        assert!(out.iter().all(|s| s.is_finite()));
        assert_eq!(c.late.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resamples_to_the_device_rate() {
        let frame = frame_samples(10_000);
        let packets = encode_tone(50, frame); // half a second
        let mut dec = PacketDecoder::new(44_100, 10_000, counters()).unwrap();
        let mut out = Vec::new();
        for (seq, p) in packets.iter().enumerate() {
            dec.push(seq as u32, p, &mut out);
        }
        assert!((out.len() as i64 - 22_050).abs() <= 2, "half a second at 44.1 kHz, got {} samples", out.len());
    }

    #[test]
    fn sequence_numbers_wrap() {
        let frame = frame_samples(5_000);
        let packets = encode_tone(3, frame);
        let c = counters();
        let mut dec = PacketDecoder::new(SAMPLE_RATE, 5_000, c.clone()).unwrap();
        let mut out = Vec::new();
        dec.push(u32::MAX - 1, &packets[0], &mut out);
        dec.push(u32::MAX, &packets[1], &mut out);
        dec.push(0, &packets[2], &mut out);
        assert_eq!(out.len(), 3 * frame);
        assert_eq!(c.late.load(Ordering::Relaxed), 0);
    }
}

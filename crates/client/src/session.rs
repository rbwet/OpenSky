//! A client session: connect, authenticate, then receive → reassemble → decode
//! → present, with input and microphone flowing the other way.
//!
//! ```text
//!  QUIC datagrams ─▶ recv task ─▶ Reassembler ─▶ bounded queue ─▶ decode thread ─▶ Presenter
//!                    (never waits for          (absorbs a decoder      (VideoToolbox,    (compositor;
//!                     a retransmission)         stall; overflow =       synchronous)      newest frame
//!                                               request a keyframe)                       only)
//! ```

use crate::input_queue::InputQueue;
use crate::stats::{ClientTimes, Stages, Summary, Window};
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use opensky_audio::{MicCapture, MicConfig, SAMPLE_RATE};
use opensky_codec::{DecodeError, Decoder};
use opensky_mac::PixelBuffer;
use opensky_protocol::clock::{now_us, OffsetEstimator};
use opensky_protocol::input::InputEvent;
use opensky_protocol::msg::{AudioCodec, ClientMsg, ClientReport, Codec, HostMsg, MicFormat, StreamInfo, StreamRequest};
use opensky_protocol::reassembly::{Output, Reassembler};
use opensky_protocol::wire::{self, parse_frame, AudioHeader};
use opensky_transport::{read_msg, write_msg, Fingerprint, Tuning};
use parking_lot::Mutex;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Frames that may wait for the decoder. A short stall (creating the decoder
/// session for the first keyframe takes tens of milliseconds) is absorbed here
/// and caught up at decode speed, showing only the newest picture. If even
/// this fills, the decoder is genuinely not keeping up: the frame is dropped
/// and a keyframe requested rather than letting latency build.
const DECODE_QUEUE: usize = 8;
/// While catching up, frames are decoded without being shown — but never for
/// longer than this, so a decoder that stays slightly behind still produces a
/// moving picture.
const MAX_PRESENT_GAP_US: u64 = 33_000;
/// An incomplete frame is given up on after this long.
const STALL_DEADLINE_US: u64 = 50_000;
/// Floor for the keyframe re-request interval (the RTT is added on top).
const KEYFRAME_RETRY_US: u64 = 150_000;
/// A host heartbeat naming a frame we never saw is acted on after this long
/// (heartbeats travel on a reliable stream and can overtake datagrams).
const HEARTBEAT_GRACE_US: u64 = 40_000;

/// Receives decoded frames. Called on the decode thread; must hand the frame
/// to the display path and return quickly.
pub trait Presenter: Send {
    /// Returns false if the frame could not be shown.
    fn present(&mut self, frame: &PixelBuffer) -> bool;
}

/// A presenter that shows nothing (headless measurement).
pub struct NullPresenter;

impl Presenter for NullPresenter {
    fn present(&mut self, _frame: &PixelBuffer) -> bool {
        true
    }
}

/// The decoder, abstracted so the recovery logic can be tested with one that
/// misbehaves on cue.
pub trait FrameDecoder: Send {
    fn decode(&mut self, codec: Codec, param_sets: &[&[u8]], access_unit: &[u8]) -> Result<Option<PixelBuffer>, DecodeError>;
}

impl FrameDecoder for Decoder {
    fn decode(&mut self, codec: Codec, param_sets: &[&[u8]], access_unit: &[u8]) -> Result<Option<PixelBuffer>, DecodeError> {
        Decoder::decode(self, codec, param_sets, access_unit)
    }
}

pub struct ClientConfig {
    pub addr: SocketAddr,
    pub token: String,
    /// The host certificate fingerprint to require. There is deliberately no
    /// "unpinned" mode here: for a host seen for the first time, call
    /// [`probe_host`], have the user approve what it returns, and pass that.
    pub pin: Fingerprint,
    pub client_name: String,
    pub request: StreamRequest,
    pub tuning: Tuning,
    /// Send the microphone to the host.
    pub mic: Option<MicConfig>,
    /// Test hook: return true to discard an incoming video datagram, to
    /// simulate packet loss. `None` in normal operation.
    #[doc(hidden)]
    pub drop_datagram: Option<DatagramFilter>,
}

/// See [`ClientConfig::drop_datagram`].
pub type DatagramFilter = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// Learns which certificate fingerprint a host presents, without sending it
/// anything (in particular, not the pairing token).
pub async fn probe_host(addr: SocketAddr, tuning: &Tuning) -> Result<Fingerprint> {
    opensky_transport::probe_fingerprint(addr, tuning).await
}

/// Things the UI may want to know about.
#[derive(Debug, Clone)]
pub enum Event {
    /// Once a second: what the last second looked like.
    Stats { summary: Summary, lost: u32, rtt_ms: f32, host_bitrate_kbps: u32, host_fps: f32 },
    Mic { ok: bool, detail: String },
    /// The session is over.
    Closed { reason: String },
}

#[derive(Default)]
struct Shared {
    window: Mutex<Window>,
    clock: Mutex<OffsetEstimator>,
    /// The decoder rejected or dropped a frame (or its queue overflowed).
    decoder_failed: AtomicBool,
    /// Frames fully reassembled, and their bytes (what actually arrived).
    frames_received: AtomicU64,
    bytes_received: AtomicU64,
    frames_presented: AtomicU64,
    /// Frames decoded but not shown because a newer one was already waiting.
    frames_skipped: AtomicU64,
    /// Frames the presenter could not show.
    present_failures: AtomicU64,
    keyframes_decoded: AtomicU64,
    keyframe_requests: AtomicU64,
    frames_lost: AtomicU32,
    host_bitrate_kbps: AtomicU32,
    host_fps_x10: AtomicU32,
    /// Newest frame id the host says it sent, and when we heard.
    host_last: Mutex<Option<(u32, u64)>>,
    /// Newest frame id accepted into the decode queue.
    last_accepted: Mutex<Option<u32>>,
}

/// A live connection to a host. Dropping it disconnects (best effort); use
/// [`Session::shutdown`] for an orderly exit.
pub struct Session {
    pub info: StreamInfo,
    conn: quinn::Connection,
    _endpoint: quinn::Endpoint,
    input: Arc<InputQueue>,
    input_writer: Option<tokio::task::JoinHandle<()>>,
    shared: Arc<Shared>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Shared with the control reader, which stops the microphone if the host
    /// turns it down.
    mic: Arc<Mutex<Option<MicCapture>>>,
    stop_decoder: Arc<AtomicBool>,
    decode_thread: Option<std::thread::JoinHandle<()>>,
}

struct QueuedFrame {
    payload: Vec<u8>,
    keyframe: bool,
    times: ClientTimes,
}

impl Session {
    /// Connects to the pinned host and starts streaming into `presenter`.
    pub async fn connect(
        config: ClientConfig,
        presenter: Box<dyn Presenter>,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Self> {
        // The pin is checked during the TLS handshake; nothing below runs
        // unless the host proved it holds the pinned certificate's key.
        let (endpoint, conn, _) = opensky_transport::connect(config.addr, Some(config.pin), &config.tuning).await?;

        // Authenticate.
        let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.context("opening the control stream")?;
        let hello = ClientMsg::Hello {
            version: opensky_protocol::PROTOCOL_VERSION,
            token: config.token.as_str().into(),
            client_name: config.client_name.clone(),
            request: config.request.clone(),
        };
        write_msg(&mut ctrl_send, &hello).await?;
        // The host may need a moment to start capture and the encoder.
        let reply = tokio::time::timeout(Duration::from_secs(20), read_msg::<HostMsg>(&mut ctrl_recv))
            .await
            .context("the host did not answer")?
            .context("reading the host's answer")?;
        let info = match reply {
            Some(HostMsg::Welcome { info, .. }) => info,
            Some(HostMsg::Rejected { reason }) => bail!("the host refused the connection: {reason}"),
            Some(other) => bail!("unexpected reply from the host: {other:?}"),
            None => bail!("the host closed the connection ({})", close_reason(&conn)),
        };

        let shared = Arc::new(Shared::default());
        let on_event: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(on_event);
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ClientMsg>();
        let input = Arc::new(InputQueue::new());
        let (frame_tx, frame_rx) = crossbeam_channel::bounded::<QueuedFrame>(DECODE_QUEUE);
        let stop_decoder = Arc::new(AtomicBool::new(false));
        let mic_slot: Arc<Mutex<Option<MicCapture>>> = Arc::default();
        let mut tasks = Vec::new();

        // Decode + present, on a dedicated thread at interactive priority.
        let decode_thread = {
            let (shared, stop) = (shared.clone(), stop_decoder.clone());
            std::thread::Builder::new()
                .name("opensky-decode".into())
                .spawn(move || decode_loop(frame_rx, Box::new(Decoder::new()), presenter, &shared, &stop))
                .context("spawning the decode thread")?
        };

        // Control stream writer. (Everything queued here is small and
        // self-limiting: a ping, a report or a keyframe request per tick.)
        tasks.push(tokio::spawn(async move {
            while let Some(msg) = ctrl_rx.recv().await {
                if write_msg(&mut ctrl_send, &msg).await.is_err() {
                    break;
                }
            }
        }));

        // Input: its own stream so it never queues behind anything else, at
        // elevated priority so QUIC schedules it first. Fed from a bounded,
        // coalescing queue so a network stall cannot turn into input lag.
        let input_writer = {
            let (conn, input) = (conn.clone(), input.clone());
            tokio::spawn(async move {
                let Ok(mut send) = conn.open_uni().await else { return };
                let _ = send.set_priority(10);
                while let Some(event) = input.pop().await {
                    if write_msg(&mut send, &event).await.is_err() {
                        return;
                    }
                }
                // Closed and drained: finish the stream and wait until the
                // host has everything, so a final `ReleaseAll` is not lost.
                let _ = send.finish();
                let _ = send.stopped().await;
            })
        };

        // Control stream reader.
        {
            let (shared, on_event, mic_slot) = (shared.clone(), on_event.clone(), mic_slot.clone());
            tasks.push(tokio::spawn(async move {
                while let Ok(Some(msg)) = read_msg::<HostMsg>(&mut ctrl_recv).await {
                    match msg {
                        HostMsg::Pong { client_us, host_us } => {
                            shared.clock.lock().add_sample(client_us, host_us, now_us());
                        }
                        HostMsg::Heartbeat { last_frame_id, bitrate_kbps, fps, .. } => {
                            shared.host_bitrate_kbps.store(bitrate_kbps, Ordering::Relaxed);
                            shared.host_fps_x10.store((fps.clamp(0.0, 1000.0) * 10.0) as u32, Ordering::Relaxed);
                            if let Some(id) = last_frame_id {
                                let mut host_last = shared.host_last.lock();
                                // Keep the time we *first* heard about this id.
                                if host_last.map(|(prev, _)| prev) != Some(id) {
                                    *host_last = Some((id, now_us()));
                                }
                            }
                        }
                        HostMsg::MicStatus { ok, detail } => {
                            if !ok {
                                // The host is not going to play it, so stop
                                // capturing: "mic unavailable" must mean the
                                // microphone is off, not that it is still
                                // being recorded and sent somewhere it is ignored.
                                let capture = mic_slot.lock().take();
                                let _ = tokio::task::spawn_blocking(move || drop(capture)).await;
                            }
                            on_event(Event::Mic { ok, detail });
                        }
                        HostMsg::Welcome { .. } | HostMsg::Rejected { .. } => {}
                    }
                }
            }));
        }

        // Datagram receive + reassembly.
        {
            let (conn, shared, ctrl_tx) = (conn.clone(), shared.clone(), ctrl_tx.clone());
            let drop_datagram = config.drop_datagram.clone();
            tasks.push(tokio::spawn(receive_loop(conn, shared, ctrl_tx, frame_tx, drop_datagram)));
        }

        // Clock sync: a quick burst at the start, then a steady trickle.
        {
            let ctrl_tx = ctrl_tx.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0u32.. {
                    if ctrl_tx.send(ClientMsg::Ping { client_us: now_us() }).is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(if i < 10 { 50 } else { 500 })).await;
                }
            }));
        }

        // Reports to the host (4 Hz) and stats to the UI (1 Hz).
        {
            let (conn, shared, ctrl_tx, on_event) = (conn.clone(), shared.clone(), ctrl_tx.clone(), on_event.clone());
            tasks.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_summary_us = now_us();
                let mut received_at_report = 0u64;
                let (mut received_at_summary, mut bytes_at_summary) = (0u64, 0u64);
                let mut lost_this_second = 0u32;
                let mut tick = 0u32;
                loop {
                    ticker.tick().await;
                    tick += 1;
                    let received = shared.frames_received.load(Ordering::Relaxed);
                    let lost = shared.frames_lost.swap(0, Ordering::Relaxed);
                    lost_this_second += lost;
                    let report = ClientReport {
                        frames_received: (received - received_at_report).min(u32::MAX as u64) as u32,
                        frames_lost: lost,
                        last_frame_id: *shared.last_accepted.lock(),
                        latency_us: shared.window.lock().mean_total_us(),
                    };
                    received_at_report = received;
                    if ctrl_tx.send(ClientMsg::Report(report)).is_err() {
                        break;
                    }
                    if tick.is_multiple_of(4) {
                        let now = now_us();
                        let bytes = shared.bytes_received.load(Ordering::Relaxed);
                        let summary = shared.window.lock().take(now - last_summary_us, received - received_at_summary, bytes - bytes_at_summary);
                        (last_summary_us, received_at_summary, bytes_at_summary) = (now, received, bytes);
                        on_event(Event::Stats {
                            summary,
                            lost: std::mem::take(&mut lost_this_second),
                            rtt_ms: conn.rtt().as_secs_f32() * 1000.0,
                            host_bitrate_kbps: shared.host_bitrate_kbps.load(Ordering::Relaxed),
                            host_fps: shared.host_fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
                        });
                    }
                }
            }));
        }

        // Tell the UI when it is over.
        {
            let (conn, on_event) = (conn.clone(), on_event.clone());
            tasks.push(tokio::spawn(async move {
                let reason = conn.closed().await;
                on_event(Event::Closed { reason: describe_close(&reason) });
            }));
        }

        // Microphone.
        if let Some(mic_config) = config.mic {
            let frame_us = mic_config.frame_us;
            match start_mic(mic_config, conn.clone()) {
                Ok(capture) => {
                    *mic_slot.lock() = Some(capture);
                    let format = MicFormat { codec: AudioCodec::Opus, sample_rate: SAMPLE_RATE, channels: 1, frame_us };
                    let _ = ctrl_tx.send(ClientMsg::Mic(Some(format)));
                }
                Err(e) => on_event(Event::Mic { ok: false, detail: format!("could not open the microphone: {e:#}") }),
            }
        }

        Ok(Self {
            info,
            conn,
            _endpoint: endpoint,
            input,
            input_writer: Some(input_writer),
            shared,
            tasks,
            mic: mic_slot,
            stop_decoder,
            decode_thread: Some(decode_thread),
        })
    }

    /// Sends an input event. Never blocks; ordering of discrete events is
    /// preserved while superseded pointer positions are dropped.
    pub fn send_input(&self, event: InputEvent) {
        self.input.push(event);
    }

    /// Frames presented since the session started.
    pub fn frames_presented(&self) -> u64 {
        self.shared.frames_presented.load(Ordering::Relaxed)
    }

    /// Frames fully received (reassembled) since the session started.
    pub fn frames_received(&self) -> u64 {
        self.shared.frames_received.load(Ordering::Relaxed)
    }

    /// Keyframes decoded since the session started. On a clean link this stays
    /// at one: every later keyframe means something was lost and recovered.
    pub fn keyframes_decoded(&self) -> u64 {
        self.shared.keyframes_decoded.load(Ordering::Relaxed)
    }

    /// Keyframe requests sent to the host.
    pub fn keyframe_requests(&self) -> u64 {
        self.shared.keyframe_requests.load(Ordering::Relaxed)
    }

    /// Frames decoded but deliberately not shown while catching up after a stall.
    pub fn frames_skipped(&self) -> u64 {
        self.shared.frames_skipped.load(Ordering::Relaxed)
    }

    /// Frames the presenter reported it could not show.
    pub fn present_failures(&self) -> u64 {
        self.shared.present_failures.load(Ordering::Relaxed)
    }

    /// Whether the microphone is currently being captured and sent.
    pub fn mic_active(&self) -> bool {
        self.mic.lock().is_some()
    }

    /// Current estimate of `host_clock - client_clock`, once known.
    pub fn clock_offset_us(&self) -> Option<i64> {
        self.shared.clock.lock().offset_us()
    }

    /// Resolves when the connection has ended.
    pub async fn closed(&self) -> String {
        describe_close(&self.conn.closed().await)
    }

    /// Orderly exit: releases anything held on the host and waits (briefly)
    /// for that to be delivered, stops the microphone, closes the connection
    /// and waits for the decode thread to finish.
    pub async fn shutdown(mut self) {
        self.input.push(InputEvent::ReleaseAll);
        self.input.close();
        if let Some(writer) = self.input_writer.take() {
            // Returns once the host has acknowledged the whole input stream.
            let _ = tokio::time::timeout(Duration::from_millis(500), writer).await;
        }
        self.conn.close(0u32.into(), b"client closed");
        self.stop_decoder.store(true, Ordering::Relaxed);
        for task in self.tasks.drain(..) {
            task.abort();
        }
        // Joining threads blocks; keep that off the async workers.
        let (mic, decode) = (self.mic.lock().take(), self.decode_thread.take());
        let _ = tokio::task::spawn_blocking(move || {
            drop(mic);
            if let Some(thread) = decode {
                let _ = thread.join();
            }
        })
        .await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"client closed");
        self.stop_decoder.store(true, Ordering::Relaxed);
        self.input.close();
        for task in &self.tasks {
            task.abort();
        }
        if let Some(writer) = &self.input_writer {
            writer.abort();
        }
    }
}

fn close_reason(conn: &quinn::Connection) -> String {
    conn.close_reason().map(|r| describe_close(&r)).unwrap_or_else(|| "no reason given".into())
}

fn describe_close(reason: &quinn::ConnectionError) -> String {
    match reason {
        quinn::ConnectionError::ApplicationClosed(c) => {
            let text = String::from_utf8_lossy(&c.reason);
            if text.is_empty() { "the host closed the connection".into() } else { format!("the host closed the connection: {text}") }
        }
        quinn::ConnectionError::LocallyClosed => "disconnected".into(),
        quinn::ConnectionError::TimedOut => "connection timed out (host unreachable)".into(),
        other => other.to_string(),
    }
}

fn start_mic(config: MicConfig, conn: quinn::Connection) -> Result<MicCapture> {
    let mut seq = 0u32;
    let mut buf = Vec::with_capacity(512);
    // Runs on the microphone's encoder thread, not the real-time audio thread.
    MicCapture::start(config, move |packet, capture_us| {
        buf.clear();
        AudioHeader { codec: AudioCodec::Opus as u8, seq, capture_us }.write(&mut buf);
        buf.extend_from_slice(packet);
        seq = seq.wrapping_add(1);
        // Unreliable by design: a late audio packet is worse than a missing one.
        let _ = conn.send_datagram(Bytes::copy_from_slice(&buf));
    })
}

async fn receive_loop(
    conn: quinn::Connection,
    shared: Arc<Shared>,
    ctrl_tx: mpsc::UnboundedSender<ClientMsg>,
    frame_tx: crossbeam_channel::Sender<QueuedFrame>,
    drop_datagram: Option<DatagramFilter>,
) {
    let mut reasm = Reassembler::new(STALL_DEADLINE_US, KEYFRAME_RETRY_US, now_us());
    let mut ticker = tokio::time::interval(Duration::from_millis(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut lost_before = 0u64;

    let request_keyframe = |ctrl_tx: &mpsc::UnboundedSender<ClientMsg>| {
        shared.keyframe_requests.fetch_add(1, Ordering::Relaxed);
        let _ = ctrl_tx.send(ClientMsg::RequestKeyframe);
    };

    loop {
        let output = tokio::select! {
            biased;
            dgram = conn.read_datagram() => {
                let Ok(dgram) = dgram else { return };
                if wire::datagram_kind(&dgram) != Some(wire::KIND_VIDEO) {
                    continue;
                }
                if drop_datagram.as_ref().is_some_and(|drop| drop(&dgram)) {
                    continue;
                }
                reasm.push(&dgram, now_us()).unwrap_or(None)
            }
            _ = ticker.tick() => {
                let now = now_us();
                // Keyframe retries should outlast a round trip plus an encode.
                reasm.set_retry_us(KEYFRAME_RETRY_US + conn.rtt().as_micros().min(2_000_000) as u64 * 2);
                let mut out = None;
                if shared.decoder_failed.swap(false, Ordering::Relaxed) {
                    out = reasm.decoder_failed(now);
                }
                // A frame the host says it sent, that we have seen nothing of
                // for a while: it was lost whole (and the screen went static).
                let stale_report = shared.host_last.lock().filter(|(_, heard)| now.saturating_sub(*heard) >= HEARTBEAT_GRACE_US);
                if let Some((id, _)) = stale_report {
                    out = out.or(reasm.note_host_progress(id, now));
                }
                out.or(reasm.poll(now))
            }
        };

        let lost_now = reasm.stats().frames_lost;
        if lost_now != lost_before {
            shared.frames_lost.fetch_add((lost_now - lost_before).min(u32::MAX as u64) as u32, Ordering::Relaxed);
            lost_before = lost_now;
        }

        match output {
            Some(Output::Frame { frame_id, keyframe, payload }) => {
                shared.frames_received.fetch_add(1, Ordering::Relaxed);
                shared.bytes_received.fetch_add(payload.len() as u64, Ordering::Relaxed);
                let frame = QueuedFrame { payload, keyframe, times: ClientTimes { received_us: now_us(), ..Default::default() } };
                match frame_tx.try_send(frame) {
                    Ok(()) => *shared.last_accepted.lock() = Some(frame_id),
                    Err(crossbeam_channel::TrySendError::Full(_)) => {
                        // The decoder is not keeping up. Dropping this frame
                        // breaks the chain, so ask for a fresh start instead of
                        // letting a queue (and latency) build.
                        shared.frames_lost.fetch_add(1, Ordering::Relaxed);
                        if reasm.decoder_failed(now_us()).is_some() {
                            request_keyframe(&ctrl_tx);
                        }
                    }
                    Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
                }
            }
            Some(Output::NeedKeyframe) => request_keyframe(&ctrl_tx),
            None => {}
        }
    }
}

fn decode_loop(
    frames: crossbeam_channel::Receiver<QueuedFrame>,
    mut decoder: Box<dyn FrameDecoder>,
    mut presenter: Box<dyn Presenter>,
    shared: &Shared,
    stop: &AtomicBool,
) {
    opensky_mac::thread::set_user_interactive();
    // After the decoder fails on (or drops) a frame, the frames that follow
    // depend on a picture we do not have: skip them until a keyframe decodes.
    let mut need_keyframe = false;
    let mut last_present_us = 0u64;

    // Tells the receive task the chain is broken so a keyframe gets requested.
    let fail = |need_keyframe: &mut bool| {
        *need_keyframe = true;
        shared.decoder_failed.store(true, Ordering::Relaxed);
    };

    loop {
        let mut frame = match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(f) => f,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                continue;
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if need_keyframe && !frame.keyframe {
            continue;
        }
        let Ok(parsed) = parse_frame(&frame.payload) else {
            fail(&mut need_keyframe);
            continue;
        };

        frame.times.decode_start_us = now_us();
        let picture = match decoder.decode(parsed.meta.codec, &parsed.param_sets, parsed.data) {
            Ok(Some(picture)) => picture,
            // "No error, but no picture" is still a picture we do not have.
            // The frames after it reference it, and if the screen now goes
            // static nothing else would ever replace it — so it is treated
            // exactly like a failure: skip to, and ask for, a keyframe. (If
            // the dropped frame *was* the recovery keyframe, this is also what
            // keeps us asking instead of silently discarding P-frames forever.)
            Ok(None) => {
                tracing::debug!("decoder produced no picture");
                fail(&mut need_keyframe);
                continue;
            }
            Err(e) => {
                tracing::debug!("decode failed: {e}");
                fail(&mut need_keyframe);
                continue;
            }
        };
        need_keyframe = false;
        frame.times.decoded_us = now_us();
        if frame.keyframe {
            shared.keyframes_decoded.fetch_add(1, Ordering::Relaxed);
        }
        // Behind, with newer frames already waiting: this one had to be decoded
        // (they depend on it) but showing it would only delay the newest
        // picture. Skip the compositor hand-off — unless it has been too long
        // since anything was shown, so that a decoder which stays slightly
        // behind still yields a moving picture rather than a frozen one.
        if !frames.is_empty() && frame.times.decoded_us.saturating_sub(last_present_us) < MAX_PRESENT_GAP_US {
            shared.frames_skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        // Framework calls on a long-lived thread need a pool to drain into.
        let shown = objc2::rc::autoreleasepool(|_| presenter.present(&picture));
        frame.times.presented_us = now_us();
        if !shown {
            shared.present_failures.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        last_present_us = frame.times.presented_us;

        let stages = shared.clock.lock().offset_us().map(|offset| Stages::compute(&parsed.meta, &frame.times, offset));
        shared.window.lock().record(stages, frame.keyframe);
        shared.frames_presented.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensky_mac::cv::{kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as NV12, PixelBufferPool};
    use opensky_protocol::wire::{write_frame_prefix, FrameMeta};
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Outcome {
        Picture,
        /// `Ok(None)`: no error, no picture.
        Dropped,
        Error,
    }

    /// A decoder that does what the script says, one entry per call, then
    /// decodes everything. Records which frames (by id byte) it was given.
    struct ScriptedDecoder {
        script: VecDeque<Outcome>,
        pool: PixelBufferPool,
        seen: Arc<StdMutex<Vec<u8>>>,
        delay: Duration,
    }

    impl FrameDecoder for ScriptedDecoder {
        fn decode(&mut self, _codec: Codec, _param_sets: &[&[u8]], access_unit: &[u8]) -> Result<Option<PixelBuffer>, DecodeError> {
            self.seen.lock().unwrap().push(access_unit[5]);
            std::thread::sleep(self.delay);
            match self.script.pop_front().unwrap_or(Outcome::Picture) {
                Outcome::Picture => Ok(Some(self.pool.get().unwrap().freeze())),
                Outcome::Dropped => Ok(None),
                Outcome::Error => Err(DecodeError::Decode(-12909)),
            }
        }
    }

    struct CountingPresenter(Arc<StdMutex<Vec<u64>>>);

    impl Presenter for CountingPresenter {
        fn present(&mut self, _frame: &PixelBuffer) -> bool {
            self.0.lock().unwrap().push(now_us());
            true
        }
    }

    /// A frame the wire parser accepts; byte 5 of its access unit is `id`.
    fn frame(id: u8, keyframe: bool) -> QueuedFrame {
        let meta = FrameMeta {
            codec: Codec::H264,
            width: 64,
            height: 64,
            display_us: now_us(),
            captured_delta_us: 0,
            encode_start_delta_us: 0,
            encode_end_delta_us: 0,
        };
        let mut payload = Vec::new();
        let sets: &[&[u8]] = if keyframe { &[&[0x67, 1, 2, 3], &[0x68, 1]] } else { &[] };
        write_frame_prefix(&meta, sets, &mut payload);
        payload.extend_from_slice(&[0, 0, 0, 3, if keyframe { 0x65 } else { 0x41 }, id, 0x80]);
        QueuedFrame { payload, keyframe, times: ClientTimes { received_us: now_us(), ..Default::default() } }
    }

    struct Harness {
        tx: Option<crossbeam_channel::Sender<QueuedFrame>>,
        shared: Arc<Shared>,
        seen: Arc<StdMutex<Vec<u8>>>,
        presented: Arc<StdMutex<Vec<u64>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Harness {
        fn new(script: &[Outcome], delay: Duration, capacity: usize) -> Self {
            let (tx, rx) = crossbeam_channel::bounded(capacity);
            let shared = Arc::new(Shared::default());
            let seen: Arc<StdMutex<Vec<u8>>> = Arc::default();
            let presented: Arc<StdMutex<Vec<u64>>> = Arc::default();
            let decoder = ScriptedDecoder { script: script.iter().copied().collect(), pool: PixelBufferPool::new(64, 64, NV12).unwrap(), seen: seen.clone(), delay };
            let presenter = CountingPresenter(presented.clone());
            let thread_shared = shared.clone();
            let thread = std::thread::spawn(move || decode_loop(rx, Box::new(decoder), Box::new(presenter), &thread_shared, &AtomicBool::new(false)));
            Self { tx: Some(tx), shared, seen, presented, thread: Some(thread) }
        }

        fn send(&self, f: QueuedFrame) {
            self.tx.as_ref().unwrap().send(f).unwrap();
        }

        /// Closes the queue and waits for the loop to drain it.
        fn finish(&mut self) {
            self.tx.take();
            self.thread.take().unwrap().join().unwrap();
        }
    }

    /// One frame at a time, with the loop idle in between, so nothing is
    /// skipped as catch-up.
    fn send_spaced(h: &Harness, frames: Vec<QueuedFrame>) {
        for f in frames {
            h.send(f);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn healthy_frames_are_all_presented() {
        let mut h = Harness::new(&[], Duration::ZERO, 16);
        send_spaced(&h, vec![frame(0, true), frame(1, false), frame(2, false)]);
        h.finish();
        assert_eq!(*h.seen.lock().unwrap(), vec![0, 1, 2]);
        assert_eq!(h.presented.lock().unwrap().len(), 3);
        assert!(!h.shared.decoder_failed.load(Ordering::Relaxed));
        assert_eq!(h.shared.keyframes_decoded.load(Ordering::Relaxed), 1);
    }

    /// The decoder silently drops the last frame before the screen goes
    /// static. That must raise the alarm (so a keyframe is requested) rather
    /// than leave the previous picture on screen forever.
    #[test]
    fn a_dropped_final_frame_requests_recovery() {
        let mut h = Harness::new(&[Outcome::Picture, Outcome::Picture, Outcome::Dropped], Duration::ZERO, 16);
        send_spaced(&h, vec![frame(0, true), frame(1, false), frame(2, false)]);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(h.presented.lock().unwrap().len(), 2);
        assert!(h.shared.decoder_failed.load(Ordering::Relaxed), "the receive task must be told, so it asks for a keyframe");

        // The keyframe sent in response is decoded and shown.
        h.shared.decoder_failed.store(false, Ordering::Relaxed);
        send_spaced(&h, vec![frame(3, true)]);
        h.finish();
        assert_eq!(h.presented.lock().unwrap().len(), 3);
        assert!(!h.shared.decoder_failed.load(Ordering::Relaxed));
    }

    /// A decode error, then the recovery keyframe itself is dropped by the
    /// decoder. The loop must keep asking — not sit discarding P-frames.
    #[test]
    fn a_dropped_recovery_keyframe_keeps_recovery_alive() {
        let script = [Outcome::Picture, Outcome::Error, Outcome::Dropped];
        let mut h = Harness::new(&script, Duration::ZERO, 32);
        // 0 = keyframe (ok), 1 = P (error), 2 = P (skipped: depends on 1)
        send_spaced(&h, vec![frame(0, true), frame(1, false), frame(2, false)]);
        std::thread::sleep(Duration::from_millis(10));
        assert!(h.shared.decoder_failed.swap(false, Ordering::Relaxed), "error reported");

        // 3 = the recovery keyframe, which the decoder drops.
        send_spaced(&h, vec![frame(3, true)]);
        std::thread::sleep(Duration::from_millis(10));
        assert!(h.shared.decoder_failed.swap(false, Ordering::Relaxed), "a dropped keyframe is reported too");

        // 4, 5 = P-frames that follow: undecodable, and not handed to the decoder.
        send_spaced(&h, vec![frame(4, false), frame(5, false)]);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(h.presented.lock().unwrap().len(), 1, "only frame 0 has been shown");

        // 6 = the next keyframe decodes, and the stream is live again.
        send_spaced(&h, vec![frame(6, true), frame(7, false)]);
        h.finish();
        assert_eq!(*h.seen.lock().unwrap(), vec![0, 1, 3, 6, 7], "frames 2, 4 and 5 never reached the decoder");
        assert_eq!(h.presented.lock().unwrap().len(), 3);
        assert_eq!(h.shared.keyframes_decoded.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn unparseable_payloads_request_recovery() {
        let mut h = Harness::new(&[], Duration::ZERO, 16);
        h.send(frame(0, true));
        let mut junk = frame(1, false);
        junk.payload.truncate(3);
        h.send(junk);
        h.send(frame(2, false));
        h.finish();
        assert_eq!(*h.seen.lock().unwrap(), vec![0], "nothing after the corrupt frame is decoded until a keyframe");
        assert!(h.shared.decoder_failed.load(Ordering::Relaxed));
    }

    /// A burst is caught up without showing every frame...
    #[test]
    fn a_backlog_is_caught_up_showing_only_the_newest() {
        let mut h = Harness::new(&[], Duration::ZERO, 64);
        h.send(frame(0, true));
        std::thread::sleep(Duration::from_millis(20));
        // Twenty frames land at once (the decoder had stalled).
        for id in 1..=20 {
            h.send(frame(id, false));
        }
        h.finish();
        assert_eq!(h.seen.lock().unwrap().len(), 21, "every frame is decoded: later ones depend on it");
        let shown = h.presented.lock().unwrap().len();
        assert!(shown <= 4, "the backlog is not presented frame by frame ({shown} shown)");
        assert!(shown >= 2, "the newest frame is shown at the end");
        assert_eq!(h.shared.frames_skipped.load(Ordering::Relaxed) as usize, 21 - shown);
    }

    /// ...but a decoder that stays slightly behind — the queue never quite
    /// empties — must still produce a moving picture.
    #[test]
    fn a_decoder_that_stays_behind_still_presents_regularly() {
        // Each decode takes 4 ms; frames arrive every 3 ms. The queue is never empty.
        let mut h = Harness::new(&[], Duration::from_millis(4), 512);
        h.send(frame(0, true));
        let started = now_us();
        for id in 1..=120u8 {
            h.send(frame(id, false));
            std::thread::sleep(Duration::from_millis(3));
        }
        h.finish();
        let elapsed_ms = (now_us() - started) / 1000;
        let shown = h.presented.lock().unwrap().clone();
        let skipped = h.shared.frames_skipped.load(Ordering::Relaxed);
        assert!(skipped > 60, "it really was behind most of the time ({skipped} skipped)");
        // Something is shown at least every MAX_PRESENT_GAP (plus one decode).
        let expect_at_least = (elapsed_ms / 45) as usize;
        assert!(shown.len() >= expect_at_least, "{} frames shown in {elapsed_ms} ms; expected at least {expect_at_least}", shown.len());
        let worst_gap = shown.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0);
        assert!(worst_gap < 80_000, "longest stretch with no new picture was {} ms", worst_gap / 1000);
    }

    #[test]
    fn a_presenter_failure_is_counted_not_reported_as_shown() {
        struct Failing;
        impl Presenter for Failing {
            fn present(&mut self, _frame: &PixelBuffer) -> bool {
                false
            }
        }
        let (tx, rx) = crossbeam_channel::bounded(4);
        let shared = Arc::new(Shared::default());
        let decoder = ScriptedDecoder { script: VecDeque::new(), pool: PixelBufferPool::new(64, 64, NV12).unwrap(), seen: Arc::default(), delay: Duration::ZERO };
        tx.send(frame(0, true)).unwrap();
        drop(tx);
        decode_loop(rx, Box::new(decoder), Box::new(Failing), &shared, &AtomicBool::new(false));
        assert_eq!(shared.frames_presented.load(Ordering::Relaxed), 0);
        assert_eq!(shared.present_failures.load(Ordering::Relaxed), 1);
    }
}

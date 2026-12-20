//! One client session: the capture → encode → send pipeline plus the control,
//! input and audio channels around it.
//!
//! ```text
//!  ScreenCaptureKit ──put──▶ LatestSlot ──take──▶ encoder thread ──▶ VideoToolbox
//!   (capture queue)        (1 frame, newest      (paces, skips under        │ output callback
//!                           wins, never blocks)   congestion, forces IDRs)   ▼
//!                                                               VideoSender ──▶ QUIC datagrams
//! ```
//!
//! Nothing between the compositor and the socket queues more than one frame,
//! and nothing copies pixels.

use crate::input::Injector;
use crate::pacer::{Action, Inputs, Pacer, Picture};
use crate::rate::{backlog_budget, Decision, RateConfig, RateController, Sample};
use crate::slot::{LatestSlot, Take};
use crate::{HostConfig, SharedStatus, SourceKind};
use anyhow::{bail, Context, Result};
use opensky_audio::{Playback, PlaybackConfig, FRAME_CHOICES_US, SAMPLE_RATE};
use opensky_capture::{fit_size, CaptureConfig, CapturedFrame, ScreenCapture, TestSource};
use opensky_codec::{EncodedFrame, Encoder, EncoderConfig, FrameTimes};
use opensky_mac::PixelBuffer;
use opensky_protocol::clock::now_us;
use opensky_protocol::input::InputEvent;
use opensky_protocol::msg::{AudioCodec, ClientMsg, HostMsg, MicFormat, StreamInfo, StreamRequest};
use opensky_protocol::wire::{self, AudioHeader, FrameMeta};
use opensky_transport::{read_msg, write_msg, SendError, SendMonitor, VideoSender};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};

/// How often the rate controller runs and a heartbeat is sent.
const CONTROL_INTERVAL: Duration = Duration::from_millis(100);
/// Replies and heartbeats waiting to be written to the client. Small: if the
/// client is not reading, they are dropped (pongs and heartbeats are only
/// useful fresh) rather than piling up in memory.
const CONTROL_QUEUE: usize = 32;
/// A control-stream write that makes no progress for this long means the
/// client has stopped reading; the session is ended.
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Consecutive frames too large to send, at the bitrate floor, before the
/// session gives up with a diagnostic instead of retrying forever.
const MAX_OVERSIZED_AT_FLOOR: u32 = 5;

/// State shared between the encoder thread, the encoder's output callback and
/// the async control tasks. All plain atomics: nothing here can block a frame.
#[derive(Default)]
pub struct Shared {
    force_keyframe: AtomicBool,
    target_fps: AtomicU32,
    bitrate_bps: AtomicU32,
    frames_sent: AtomicU64,
    bytes_sent: AtomicU64,
    encode_us: AtomicU32,
    /// Tag of the newest submission that was actually sent (see `FrameTimes::tag`).
    delivered_tag: AtomicU64,
    /// Frames held back because the send queue had a backlog.
    held_for_congestion: AtomicU64,
    /// Frames the network layer refused (queue full or connection trouble).
    send_refused: AtomicU64,
    /// Frames that could not be sent at any queue level (too big to fragment
    /// or to fit the send queue), since the rate loop last looked.
    frames_too_large: AtomicU32,
    /// How many such frames in a row, with no frame sent in between. Kept by
    /// the (serialised) output callback, so the order of successes and
    /// failures is exact.
    consecutive_too_large: AtomicU32,
    encode_errors: AtomicU64,
    client_frames_lost: AtomicU32,
    client_latency_us: AtomicU32,
    /// Fired when the frame source dies (display removed, permission revoked).
    source_stopped: Notify,
    stop_reason: Mutex<Option<String>>,
}

/// Held only to keep the frame source alive; dropping it stops capture.
#[allow(dead_code)]
enum Source {
    Screen(ScreenCapture),
    Test(TestSource),
}

/// The running video pipeline. Dropping it stops capture, drains the encoder
/// and joins the encoder thread.
struct Pipeline {
    source: Option<Source>,
    slot: Arc<LatestSlot<CapturedFrame>>,
    thread: Option<JoinHandle<()>>,
    encoder: Arc<Encoder>,
    monitor: SendMonitor,
    shared: Arc<Shared>,
    width: u32,
    height: u32,
    fps: u32,
    display_id: u32,
    rate: RateConfig,
}

impl Pipeline {
    fn start(conn: quinn::Connection, cfg: &HostConfig, req: &StreamRequest) -> Result<Self> {
        let fps = req.fps.clamp(1, cfg.max_fps.max(1));
        let max_w = req.max_width.clamp(320, 7680);
        let max_h = req.max_height.clamp(200, 4320);
        let max_bps = req.max_bitrate_kbps.saturating_mul(1000).clamp(cfg.min_bitrate_bps, cfg.max_bitrate_bps.max(cfg.min_bitrate_bps));
        let start_bps = cfg.start_bitrate_bps.clamp(cfg.min_bitrate_bps, max_bps);

        let shared = Arc::new(Shared::default());
        shared.target_fps.store(fps, Ordering::Relaxed);
        shared.bitrate_bps.store(start_bps, Ordering::Relaxed);
        shared.force_keyframe.store(true, Ordering::Relaxed); // the first frame must be a keyframe

        let slot: Arc<LatestSlot<CapturedFrame>> = Arc::new(LatestSlot::new());
        let sink_slot = slot.clone();
        // The capture callback does exactly one thing: drop the frame in the slot.
        let sink = Box::new(move |frame: CapturedFrame| sink_slot.put(frame));

        let main_display = unsafe { opensky_mac::cg::CGMainDisplayID() };
        let (source, width, height, display_id) = match cfg.source {
            SourceKind::Screen => {
                let stop_shared = shared.clone();
                let capture = ScreenCapture::start(
                    CaptureConfig {
                        display_index: req.display_index,
                        max_width: max_w,
                        max_height: max_h,
                        fps,
                        show_cursor: req.show_cursor,
                        queue_depth: cfg.queue_depth,
                    },
                    sink,
                    move |why| {
                        *stop_shared.stop_reason.lock() = Some(format!("screen capture stopped: {why}"));
                        stop_shared.source_stopped.notify_one();
                    },
                )
                .context("starting screen capture")?;
                let (w, h) = capture.size();
                let id = capture.display().display_id;
                (Source::Screen(capture), w, h, id)
            }
            SourceKind::Test => {
                let (w, h) = fit_size(cfg.test_size, (max_w, max_h));
                let (w, h) = (w.max(opensky_capture::pattern::MIN_WIDTH as u32), h.max(opensky_capture::pattern::MIN_HEIGHT as u32));
                let src = TestSource::start_limited(w, h, fps, cfg.test_frame_limit, sink).context("starting the test source")?;
                (Source::Test(src), w, h, main_display)
            }
        };

        let (mut sender, monitor) = VideoSender::new(conn);
        let out_shared = shared.clone();
        // Once a frame fails to go out, the frames after it are undecodable for
        // the receiver. Withhold them until a keyframe has actually been sent.
        let mut chain_broken = false;
        let on_frame = move |f: EncodedFrame<'_>| {
            if chain_broken && !f.keyframe {
                return;
            }
            let t = &f.times;
            let meta = FrameMeta {
                codec: f.codec,
                width: f.width.min(u16::MAX as u32) as u16,
                height: f.height.min(u16::MAX as u32) as u16,
                display_us: t.display_us,
                captured_delta_us: FrameMeta::delta(t.display_us, t.captured_us),
                encode_start_delta_us: FrameMeta::delta(t.display_us, t.encode_start_us),
                encode_end_delta_us: FrameMeta::delta(t.display_us, f.encode_end_us),
            };
            match sender.send(&meta, f.keyframe, f.param_sets, f.data) {
                Ok(sent) => {
                    chain_broken = false;
                    // This submission made it out; the pacer stops retrying it.
                    out_shared.delivered_tag.fetch_max(t.tag, Ordering::Relaxed);
                    out_shared.consecutive_too_large.store(0, Ordering::Relaxed);
                    if f.keyframe {
                        // The demand is met only now, by a keyframe that was
                        // really sent — not when one was merely submitted. (A
                        // request that arrives later sets the flag again.)
                        out_shared.force_keyframe.store(false, Ordering::Relaxed);
                    }
                    out_shared.frames_sent.fetch_add(1, Ordering::Relaxed);
                    out_shared.bytes_sent.fetch_add(sent.bytes as u64, Ordering::Relaxed);
                    let took = f.encode_end_us.saturating_sub(t.encode_start_us).min(u32::MAX as u64) as u32;
                    let prev = out_shared.encode_us.load(Ordering::Relaxed);
                    let ewma = if prev == 0 { took } else { (prev as u64 * 7 / 8 + took as u64 / 8) as u32 };
                    out_shared.encode_us.store(ewma, Ordering::Relaxed);
                }
                Err(e) => {
                    chain_broken = true;
                    out_shared.send_refused.fetch_add(1, Ordering::Relaxed);
                    out_shared.force_keyframe.store(true, Ordering::Relaxed);
                    // Both mean "this frame can never be sent as produced":
                    // waiting will not help, the encoder must make it smaller.
                    if matches!(e, SendError::ExceedsCapacity { .. } | SendError::Unfragmentable(_)) {
                        out_shared.frames_too_large.fetch_add(1, Ordering::Relaxed);
                        out_shared.consecutive_too_large.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        };

        let encoder = Arc::new(
            Encoder::new(
                EncoderConfig {
                    codec: req.codec,
                    width,
                    height,
                    fps,
                    bitrate_bps: start_bps,
                    max_bitrate_bps: max_bps,
                    keyframe_interval_s: cfg.keyframe_interval_s,
                    rate_control: cfg.rate_control,
                },
                on_frame,
            )
            .context("creating the hardware encoder")?,
        );

        let thread = {
            let (slot, encoder, monitor, shared) = (slot.clone(), encoder.clone(), monitor.clone(), shared.clone());
            std::thread::Builder::new()
                .name("opensky-encode".into())
                .spawn(move || encoder_loop(&slot, &encoder, &monitor, &shared, fps))
                .context("spawning the encoder thread")?
        };

        let rate = RateConfig { min_bps: cfg.min_bitrate_bps, max_bps, start_bps, max_fps: fps, min_fps: fps.min(15) };
        Ok(Self { source: Some(source), slot, thread: Some(thread), encoder, monitor, shared, width, height, fps, display_id, rate })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Stop frames arriving, then release the encoder thread, then (when the
        // last Arc<Encoder> goes) drain and tear down the VideoToolbox session.
        self.source.take();
        self.slot.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn encoder_loop(slot: &LatestSlot<CapturedFrame>, encoder: &Encoder, monitor: &SendMonitor, shared: &Shared, source_fps: u32) {
    opensky_mac::thread::set_user_interactive();
    let mut pacer = Pacer::new(source_fps);
    // The newest captured frame not yet encoded (held for pacing or congestion).
    let mut pending: Option<CapturedFrame> = None;
    // The last picture submitted, kept so it can be submitted again: for a
    // keyframe on demand, or because it never came out, while the screen is static.
    let mut last: Option<PixelBuffer> = None;
    let mut tag = 0u64;

    loop {
        let now = now_us();
        let target_fps = shared.target_fps.load(Ordering::Relaxed).max(1);
        let inputs = Inputs {
            now_us: now,
            pending_captured_us: pending.as_ref().map(|f| f.captured_us),
            has_last: last.is_some(),
            want_keyframe: shared.force_keyframe.load(Ordering::Relaxed) || encoder.chain_broken(),
            backlog_bytes: monitor.backlog(),
            backlog_budget: backlog_budget(shared.bitrate_bps.load(Ordering::Relaxed)),
            target_fps,
            delivered_tag: shared.delivered_tag.load(Ordering::Relaxed),
        };
        match pacer.decide(&inputs) {
            Action::Wait(timeout) => match slot.take(timeout) {
                Take::Item(frame) => pending = Some(frame), // an older waiting frame is simply superseded
                Take::Closed => return,
                Take::TimedOut => {}
            },
            Action::Encode { picture, keyframe } => {
                let (buffer, mut times) = match (picture, pending.take(), &last) {
                    (Picture::Pending, Some(f), _) => {
                        (f.pixel_buffer, FrameTimes { display_us: f.display_us, captured_us: f.captured_us, ..Default::default() })
                    }
                    // The previous picture again, stamped "now" so it does not
                    // look like an old frame in the client's latency figures.
                    (_, _, Some(buffer)) => (buffer.clone(), FrameTimes { display_us: now, captured_us: now, ..Default::default() }),
                    _ => continue, // the pacer only asks for what exists
                };
                tag += 1;
                times.tag = tag;
                pacer.submitted(now, tag, keyframe, target_fps);
                if encoder.encode(&buffer, times, keyframe).is_err() {
                    shared.encode_errors.fetch_add(1, Ordering::Relaxed);
                    // The encoder has marked its own chain broken, which the
                    // pacer sees as a keyframe demand on the next pass.
                }
                last = Some(buffer);
                shared.held_for_congestion.store(pacer.held_for_congestion(), Ordering::Relaxed);
                // Pick up a capture that arrived while the encoder was busy.
                match slot.take(Duration::ZERO) {
                    Take::Item(frame) => pending = Some(frame),
                    Take::Closed => return,
                    Take::TimedOut => {}
                }
            }
        }
    }
}

/// Everything a session needs from the server.
pub struct SessionParams {
    pub conn: quinn::Connection,
    pub ctrl_send: quinn::SendStream,
    pub ctrl_recv: quinn::RecvStream,
    pub client_name: String,
    pub request: StreamRequest,
    pub cfg: Arc<HostConfig>,
    pub status: SharedStatus,
    pub cancel: watch::Receiver<bool>,
}

/// Runs a session to completion. Returns when the client disconnects, the
/// session is replaced, or something fails. Whatever the reason, the pipeline
/// is torn down on a blocking thread before this returns.
pub async fn run(p: SessionParams) -> Result<()> {
    let SessionParams { conn, mut ctrl_send, ctrl_recv, client_name, request, cfg, status, mut cancel } = p;

    // Starting capture and the encoder blocks (system round trips), so it runs
    // off the async workers. It cannot be interrupted, but a session that is
    // cancelled meanwhile still waits for it — so that whatever was started is
    // properly torn down rather than leaked.
    let starting = {
        let (conn, cfg, request) = (conn.clone(), cfg.clone(), request.clone());
        tokio::task::spawn_blocking(move || Pipeline::start(conn, &cfg, &request))
    };
    let pipeline = match starting.await? {
        Ok(pipeline) => pipeline,
        Err(e) => {
            let reason = format!("{e:#}");
            // Best effort, and bounded: a client that is not reading must not
            // be able to hold the session (and whoever waits on it) hostage.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let _ = write_msg(&mut ctrl_send, &HostMsg::Rejected { reason: reason.clone() }).await;
                let _ = ctrl_send.finish();
                let _ = ctrl_send.stopped().await;
            })
            .await;
            conn.close(2u32.into(), b"could not start streaming");
            bail!("could not start streaming for {client_name}: {reason}");
        }
    };

    let playback: Arc<Mutex<Option<Playback>>> = Arc::new(Mutex::new(None));
    let serve = serve(&conn, ctrl_send, ctrl_recv, &pipeline, &cfg, &status, &client_name, &request, playback.clone());
    let result = tokio::select! {
        r = serve => r,
        reason = conn.closed() => { tracing::info!(client = %client_name, %reason, "client disconnected"); Ok(()) }
        _ = cancel.changed() => { tracing::info!(client = %client_name, "session replaced or host shutting down"); Ok(()) }
        _ = pipeline.shared.source_stopped.notified() => {
            Err(anyhow::anyhow!(pipeline.shared.stop_reason.lock().take().unwrap_or_else(|| "frame source stopped".into())))
        }
    };

    // The single exit path: every way out of the session ends up here.
    conn.close(0u32.into(), b"session ended");
    status.lock().client = None;
    // Teardown joins a thread and talks to the WindowServer: not on an async worker.
    let playback = playback.lock().take();
    let _ = tokio::task::spawn_blocking(move || {
        drop(pipeline);
        drop(playback);
    })
    .await;
    result
}

/// The body of a session, once the pipeline is running. Dropped (cancelled) by
/// `run` when the session ends for any other reason.
#[allow(clippy::too_many_arguments)]
async fn serve(
    conn: &quinn::Connection,
    mut ctrl_send: quinn::SendStream,
    ctrl_recv: quinn::RecvStream,
    pipeline: &Pipeline,
    cfg: &Arc<HostConfig>,
    status: &SharedStatus,
    client_name: &str,
    request: &StreamRequest,
    playback: Arc<Mutex<Option<Playback>>>,
) -> Result<()> {
    let injector = if cfg.allow_input && opensky_mac::cg::has_accessibility_access() { Injector::new(pipeline.display_id) } else { None };
    let info = StreamInfo {
        codec: request.codec,
        width: pipeline.width,
        height: pipeline.height,
        fps: pipeline.fps,
        bitrate_kbps: pipeline.rate.start_bps / 1000,
        host_name: cfg.host_name.clone(),
        input_enabled: injector.is_some(),
    };
    tracing::info!(
        client = %client_name, remote = %conn.remote_address(), codec = ?info.codec, width = info.width, height = info.height,
        fps = info.fps, hardware = ?pipeline.encoder.is_hardware(), low_latency_rc = pipeline.encoder.low_latency_rate_control(),
        input = info.input_enabled, "session started"
    );
    let welcome = HostMsg::Welcome { version: opensky_protocol::PROTOCOL_VERSION, info: info.clone() };
    tokio::time::timeout(CONTROL_WRITE_TIMEOUT, write_msg(&mut ctrl_send, &welcome))
        .await
        .context("the client did not accept the Welcome message")??;

    let (tx, mut rx) = mpsc::channel::<HostMsg>(CONTROL_QUEUE);
    let writer = async {
        while let Some(msg) = rx.recv().await {
            tokio::time::timeout(CONTROL_WRITE_TIMEOUT, write_msg(&mut ctrl_send, &msg))
                .await
                .context("the client stopped reading the control stream")??;
        }
        anyhow::Ok(())
    };
    let control = control_loop(ctrl_recv, tx.clone(), pipeline, cfg, playback.clone());
    let input = input_loop(conn.clone(), injector, cfg.input_observer.clone());
    let audio = audio_loop(conn.clone(), playback);
    let rate = rate_loop(conn.clone(), pipeline, tx.clone(), status, client_name, &info);

    tokio::select! {
        r = writer => r.context("control stream (write)"),
        r = control => r.context("control stream (read)"),
        r = input => r.context("input stream"),
        r = audio => r,
        r = rate => r,
    }
}

async fn control_loop(
    mut recv: quinn::RecvStream,
    tx: mpsc::Sender<HostMsg>,
    pipeline: &Pipeline,
    cfg: &Arc<HostConfig>,
    playback: Arc<Mutex<Option<Playback>>>,
) -> Result<()> {
    let shared = &pipeline.shared;
    loop {
        let Some(msg) = read_msg::<ClientMsg>(&mut recv).await? else {
            return Ok(()); // client finished the stream
        };
        match msg {
            ClientMsg::Ping { client_us } => {
                // Stamped now, with the freshest possible host time. If the
                // client is not draining replies the pong is dropped: a stale
                // one is useless for clock sync, and nothing may queue without bound.
                let _ = tx.try_send(HostMsg::Pong { client_us, host_us: now_us() });
            }
            ClientMsg::RequestKeyframe => {
                shared.force_keyframe.store(true, Ordering::Relaxed);
                pipeline.slot.poke(); // do not wait for the next captured frame
            }
            ClientMsg::Report(report) => {
                shared.client_frames_lost.fetch_add(report.frames_lost, Ordering::Relaxed);
                shared.client_latency_us.store(report.latency_us, Ordering::Relaxed);
            }
            ClientMsg::Mic(None) => {
                let old = playback.lock().take();
                if old.is_some() {
                    tracing::info!("mic passthrough stopped");
                }
                // Dropping joins the audio thread; keep that off the async worker.
                let _ = tokio::task::spawn_blocking(move || drop(old)).await;
            }
            ClientMsg::Mic(Some(format)) => {
                let reply = start_mic(&format, cfg, &playback).await;
                let (ok, detail) = match reply {
                    Ok(detail) => (true, detail),
                    Err(e) => (false, format!("{e:#}")),
                };
                if ok {
                    tracing::info!(%detail, "mic passthrough started");
                } else {
                    tracing::warn!(%detail, "mic passthrough unavailable");
                }
                // Worth waiting for (briefly): the client acts on this one.
                let _ = tokio::time::timeout(CONTROL_WRITE_TIMEOUT, tx.send(HostMsg::MicStatus { ok, detail })).await;
            }
            ClientMsg::Bye => return Ok(()),
            ClientMsg::Hello { .. } => bail!("unexpected second Hello"),
        }
    }
}

async fn start_mic(format: &MicFormat, cfg: &Arc<HostConfig>, playback: &Arc<Mutex<Option<Playback>>>) -> Result<String> {
    if !cfg.allow_mic {
        bail!("mic passthrough is disabled on this host");
    }
    if format.codec != AudioCodec::Opus || format.sample_rate != SAMPLE_RATE || format.channels != 1 || !FRAME_CHOICES_US.contains(&format.frame_us) {
        bail!("unsupported mic format {format:?} (expected Opus, 48 kHz, mono)");
    }
    let config = PlaybackConfig {
        device: cfg.mic_device.clone(),
        target_buffer_us: cfg.mic_buffer_us,
        max_buffer_us: (cfg.mic_buffer_us * 4).max(40_000),
        frame_us: format.frame_us,
        ..PlaybackConfig::default()
    };
    let old = playback.lock().take();
    let started = tokio::task::spawn_blocking(move || {
        drop(old);
        Playback::start(config)
    })
    .await??;
    let detail = format!("playing into {:?} at {} Hz, {} ms cushion", started.device_name(), started.device_rate(), cfg.mic_buffer_us / 1000);
    *playback.lock() = Some(started);
    Ok(detail)
}

async fn input_loop(
    conn: quinn::Connection,
    mut injector: Option<Injector>,
    observer: Option<crate::InputObserver>,
) -> Result<()> {
    let mut recv = match conn.accept_uni().await {
        Ok(r) => r,
        Err(_) => return Ok(()), // connection closed before the client opened it
    };
    let result = async {
        while let Some(event) = read_msg::<InputEvent>(&mut recv).await? {
            if let Some(observe) = &observer {
                observe(&event);
            }
            if let Some(inj) = injector.as_mut() {
                inj.handle(&event, now_us());
            }
        }
        anyhow::Ok(())
    }
    .await;
    // Whatever happened, never leave a key or button held down on the host.
    if let Some(inj) = injector.as_mut() {
        inj.release_all();
    }
    result?;
    // The client finished its input stream cleanly. That ends input, not the
    // session: video keeps flowing until the connection itself closes.
    std::future::pending::<()>().await;
    Ok(())
}

async fn audio_loop(conn: quinn::Connection, playback: Arc<Mutex<Option<Playback>>>) -> Result<()> {
    loop {
        let dgram = match conn.read_datagram().await {
            Ok(d) => d,
            Err(_) => return Ok(()),
        };
        if wire::datagram_kind(&dgram) != Some(wire::KIND_AUDIO) {
            continue;
        }
        if let Ok((header, payload)) = AudioHeader::parse(&dgram) {
            if let Some(p) = playback.lock().as_ref() {
                p.push_packet(header.seq, payload);
            }
        }
    }
}

async fn rate_loop(
    conn: quinn::Connection,
    pipeline: &Pipeline,
    tx: mpsc::Sender<HostMsg>,
    status: &SharedStatus,
    client_name: &str,
    info: &StreamInfo,
) -> Result<()> {
    let shared = &pipeline.shared;
    let mut controller = RateController::new(pipeline.rate.clone());
    let mut ticker = tokio::time::interval(CONTROL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut prev_path = conn.stats().path;
    let mut prev_bytes = 0u64;
    // (time, frames_sent) samples covering the last second, for measured fps.
    let mut history: VecDeque<(u64, u64)> = VecDeque::with_capacity(12);
    let mut last_log_us = now_us();
    let mut last_refused = 0u64;
    let mut was_at_floor = controller.at_floor();

    loop {
        ticker.tick().await;
        let now = now_us();
        let path = conn.stats().path;
        let bytes = shared.bytes_sent.load(Ordering::Relaxed);
        let sample = Sample {
            now_us: now,
            rtt_us: path.rtt.as_micros().min(u64::MAX as u128) as u64,
            sent_packets: path.sent_packets.saturating_sub(prev_path.sent_packets),
            lost_packets: path.lost_packets.saturating_sub(prev_path.lost_packets),
            backlog_bytes: pipeline.monitor.backlog(),
            sent_bytes: bytes.saturating_sub(prev_bytes),
            client_frames_lost: shared.client_frames_lost.swap(0, Ordering::Relaxed),
        };
        prev_path = path;
        prev_bytes = bytes;

        let mut decision = controller.update(&sample);
        // Frames too large to send at all: shrink them now, and if that is no
        // longer possible, eventually give up with an explanation.
        if shared.frames_too_large.swap(0, Ordering::Relaxed) > 0 {
            // The give-up threshold is about failures *at the minimum bitrate*.
            // `was_at_floor` is the state those failures happened in (the end
            // of the previous tick), so failures on the way down never count.
            if was_at_floor && shared.consecutive_too_large.load(Ordering::Relaxed) >= MAX_OVERSIZED_AT_FLOOR {
                // Already as small as the bitrate can make them, and several
                // in a row (with nothing sent in between) still cannot be
                // sent. Retrying forever would leave the client connected to
                // a stream that never starts.
                bail!(
                    "encoded frames are too large to send even at the minimum bitrate ({} kbps) at {}x{}; \
                     ask for a smaller stream (--max-size) or raise the host's send buffer",
                    controller.current().bitrate_bps / 1000,
                    info.width,
                    info.height
                );
            }
            decision = controller.frame_too_large(now).or(decision);
        }
        // Start the streak afresh on arriving at the floor — judged after
        // *both* decisions above, since either can be what takes us there.
        let at_floor = controller.at_floor();
        if at_floor && !was_at_floor {
            shared.consecutive_too_large.store(0, Ordering::Relaxed);
        }
        was_at_floor = at_floor;
        if let Some(Decision { bitrate_bps, fps }) = decision {
            pipeline.encoder.set_bitrate(bitrate_bps);
            pipeline.encoder.set_expected_fps(fps);
            shared.bitrate_bps.store(bitrate_bps, Ordering::Relaxed);
            shared.target_fps.store(fps, Ordering::Relaxed);
            tracing::debug!(bitrate_kbps = bitrate_bps / 1000, fps, rtt_us = sample.rtt_us, backlog = sample.backlog_bytes, "rate change");
        }

        let frames = shared.frames_sent.load(Ordering::Relaxed);
        history.push_back((now, frames));
        while history.front().is_some_and(|(t, _)| now - *t > 1_000_000) {
            history.pop_front();
        }
        let measured_fps = match (history.front(), history.back()) {
            (Some((t0, f0)), Some((t1, f1))) if t1 > t0 => (f1 - f0) as f32 * 1_000_000.0 / (t1 - t0) as f32,
            _ => 0.0,
        };
        let current = controller.current();
        let encode_us = shared.encode_us.load(Ordering::Relaxed);
        // Coalesced by dropping: if the queue is full the client is behind on
        // heartbeats anyway, and the next one supersedes this.
        match tx.try_send(HostMsg::Heartbeat {
            last_frame_id: pipeline.monitor.last_frame_id(),
            bitrate_kbps: current.bitrate_bps / 1000,
            fps: measured_fps,
            encode_us,
        }) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
        }

        let client_latency_us = shared.client_latency_us.load(Ordering::Relaxed);
        status.lock().client = Some(crate::ClientStatus {
            name: client_name.to_owned(),
            addr: conn.remote_address().to_string(),
            width: info.width,
            height: info.height,
            target_fps: current.fps,
            fps: measured_fps,
            bitrate_kbps: current.bitrate_bps / 1000,
            encode_ms: encode_us as f32 / 1000.0,
            rtt_ms: sample.rtt_us as f32 / 1000.0,
            latency_ms: client_latency_us as f32 / 1000.0,
        });

        if now - last_log_us >= 5_000_000 {
            last_log_us = now;
            let refused = shared.send_refused.load(Ordering::Relaxed);
            tracing::info!(
                client = %client_name,
                fps = format_args!("{measured_fps:.1}"),
                target_kbps = current.bitrate_bps / 1000,
                encode_ms = format_args!("{:.2}", encode_us as f32 / 1000.0),
                rtt_ms = format_args!("{:.2}", sample.rtt_us as f32 / 1000.0),
                latency_ms = format_args!("{:.1}", client_latency_us as f32 / 1000.0),
                held = shared.held_for_congestion.load(Ordering::Relaxed),
                refused_since_last = refused - last_refused,
                encode_errors = shared.encode_errors.load(Ordering::Relaxed),
                "streaming"
            );
            last_refused = refused;
        }
    }
}


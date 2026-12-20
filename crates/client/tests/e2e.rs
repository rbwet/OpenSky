//! End to end over loopback: a real host (synthetic frame source, hardware
//! encoder) streaming to a real client (reassembly, hardware decoder).
//!
//! Besides the clean-link path these inject faults — dropped datagrams, a
//! screen that goes static, a slow human — because that is where a low-latency
//! pipeline with no retransmission actually breaks.
#![cfg(target_os = "macos")]

use opensky_capture::pattern;
use opensky_client::session::{probe_host, ClientConfig, DatagramFilter, Event, Presenter, Session};
use opensky_codec::RateControl;
use opensky_host::{server, HostConfig, SharedStatus, SourceKind};
use opensky_mac::PixelBuffer;
use opensky_protocol::input::{InputEvent, MouseButton};
use opensky_protocol::msg::{Codec, StreamRequest};
use opensky_protocol::wire::FragHeader;
use opensky_transport::{Fingerprint, Identity, Tuning};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Host {
    addr: SocketAddr,
    fingerprint: Fingerprint,
    status: SharedStatus,
    /// Every input event the host received, in order.
    input: Arc<Mutex<Vec<InputEvent>>>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Host {
    async fn stop(self) {
        let _ = self.shutdown.send(true);
        self.task.await.unwrap().unwrap();
    }
}

fn start_host(rate_control: RateControl, size: (u32, u32), frame_limit: Option<u32>) -> Host {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let input: Arc<Mutex<Vec<InputEvent>>> = Arc::default();
    let observed = input.clone();
    let cfg = Arc::new(HostConfig {
        token: TOKEN.into(),
        host_name: "test-host".into(),
        source: SourceKind::Test,
        test_size: size,
        test_frame_limit: frame_limit,
        rate_control,
        min_bitrate_bps: 500_000,
        start_bitrate_bps: 8_000_000,
        max_bitrate_bps: 30_000_000,
        max_fps: 120,
        queue_depth: 3,
        keyframe_interval_s: None,
        // Never inject into the desktop the tests run on. Input events are
        // still received and handed to `input_observer`, which is what the
        // tests assert on; they just must not reach CGEventPost (they would
        // type into, and drag things around in, whatever app has focus).
        allow_input: false,
        allow_mic: false,
        mic_device: "BlackHole".into(),
        mic_buffer_us: 10_000,
        tuning: tuning.clone(),
        input_observer: Some(Arc::new(move |event| observed.lock().unwrap().push(*event))),
    });
    let endpoint = opensky_transport::server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = endpoint.local_addr().unwrap();
    let status: SharedStatus = Arc::default();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(server::serve(endpoint, cfg, status.clone(), rx));
    Host { addr, fingerprint: identity.fingerprint(), status, input, shutdown, task }
}

fn client_config(host: &Host, codec: Codec, fps: u32) -> ClientConfig {
    ClientConfig {
        addr: host.addr,
        token: TOKEN.into(),
        pin: host.fingerprint,
        client_name: "e2e-test".into(),
        request: StreamRequest { codec, max_width: 1920, max_height: 1080, fps, ..StreamRequest::default() },
        tuning: Tuning::default(),
        mic: None,
        drop_datagram: None,
    }
}

/// Records the pattern index of every presented frame.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Option<u32>>>>);

impl Recorder {
    fn snapshot(&self) -> Vec<Option<u32>> {
        self.0.lock().unwrap().clone()
    }

    fn last_index(&self) -> Option<u32> {
        self.0.lock().unwrap().last().copied().flatten()
    }
}

impl Presenter for Recorder {
    fn present(&mut self, frame: &PixelBuffer) -> bool {
        assert!(!frame.io_surface().is_null(), "presented frames must be IOSurface-backed");
        self.0.lock().unwrap().push(pattern::read_index(frame));
        true
    }
}

type Events = Arc<Mutex<Vec<Event>>>;

async fn connect(cfg: ClientConfig, recorder: &Recorder) -> (Session, Events) {
    let events: Events = Arc::default();
    let sink = events.clone();
    let session = Session::connect(cfg, Box::new(recorder.clone()), move |e| sink.lock().unwrap().push(e)).await.expect("connect");
    (session, events)
}

/// Polls `condition` until it holds or `timeout` passes.
async fn eventually(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

/// The streaming tests each drive a hardware encoder and decoder at full rate
/// and assert on timing, so they run one at a time rather than competing.
static ONE_STREAM_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn stream_and_check(codec: Codec, rate_control: RateControl, size: (u32, u32), fps: u32) {
    let _exclusive = ONE_STREAM_AT_A_TIME.lock().await;
    let host = start_host(rate_control, size, None);
    let recorder = Recorder::default();
    let (session, events) = connect(client_config(&host, codec, fps), &recorder).await;

    assert_eq!((session.info.width, session.info.height), size);
    assert_eq!(session.info.codec, codec);
    assert_eq!(session.info.fps, fps);
    assert_eq!(session.info.host_name, "test-host");

    const SECONDS: u64 = 4;
    tokio::time::sleep(Duration::from_secs(SECONDS)).await;
    assert!(session.clock_offset_us().is_some(), "clock sync completed");
    // Same machine, same clock: the estimated offset must be tiny.
    assert!(session.clock_offset_us().unwrap().abs() < 2_000, "offset {} us", session.clock_offset_us().unwrap());

    // One consistent snapshot of what was presented (the decoder keeps running).
    let indices = recorder.snapshot();
    let presented = indices.len() as u64;
    let events = events.lock().unwrap().clone();

    // Throughput: essentially every source frame arrives.
    let expected = SECONDS * fps as u64;
    assert!(presented as f64 > expected as f64 * 0.9, "{presented} frames in {SECONDS}s at {fps} fps");
    // Start-up (creating the decoder session) may put the decoder a few frames
    // behind; it catches up by not showing those, never by breaking the chain.
    let skipped = session.frames_skipped();
    // Allow a third of a second of start-up, whatever the frame rate.
    let startup = (fps / 3) as u64;
    assert!(skipped <= startup, "{skipped} frames skipped while catching up");
    assert_eq!(session.present_failures(), 0);

    // Identity: every presented frame carries a readable index, strictly increasing.
    let ids: Vec<u32> = indices.iter().map(|i| i.expect("barcode readable after encode+decode")).collect();
    assert!(ids.windows(2).all(|w| w[1] > w[0]), "frames presented out of order");
    // Source frames that were never shown. None are *lost* (asserted below);
    // the only legitimate reasons are start-up ones: the host's encoder was
    // still starting when early frames were captured (the newest simply
    // supersedes them in the slot), and the client's catch-up skips.
    let missing: u64 = ids.windows(2).map(|w| (w[1] - w[0] - 1) as u64).sum();
    assert!(missing <= startup, "{missing} source frames never shown (client skipped {skipped})");
    assert!(ids[0] as u64 <= startup, "the first frame shown was source frame {}", ids[0]);
    // After start-up essentially nothing is missing. (A frame may still be
    // superseded now and then if the machine hiccups for longer than a frame
    // interval: by design the pipeline shows the newest frame rather than
    // queueing. That is not loss, and it must stay rare.)
    let settled = &ids[ids.len() / 4..];
    let settled_missing: u32 = settled.windows(2).map(|w| w[1] - w[0] - 1).sum();
    assert!(settled_missing as usize * 100 <= settled.len(), "{settled_missing} of {} frames superseded in steady state", settled.len());

    // Latency: measured, sane, and low.
    let summaries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Stats { summary, lost, .. } => Some((summary.clone(), *lost)),
            _ => None,
        })
        .collect();
    assert!(summaries.len() >= 3, "a stats event per second, got {}", summaries.len());
    // Not one frame lost, from the very first second: on a clean link the
    // start-up keyframe is the only keyframe ever needed.
    assert_eq!(summaries.iter().map(|(_, lost)| lost).sum::<u32>(), 0, "frames lost on loopback");
    assert_eq!(session.keyframes_decoded(), 1, "exactly one keyframe for the whole session");
    assert_eq!(session.keyframe_requests(), 0, "and the client never had to ask for one");
    // Skip the first second (encoder and rate control warming up).
    let steady: Vec<_> = summaries.iter().skip(1).collect();
    for (s, _) in &steady {
        assert!(s.timed, "latency is measured once the clocks are synced");
        let m = &s.mean;
        let parts = m.capture + m.encode_wait + m.encode + m.network + m.decode_wait + m.decode + m.present;
        assert!((parts - m.total).abs() < 0.05, "stages ({parts:.3}) must account for the total ({:.3})", m.total);
        assert!(m.total > 1.0, "a hardware encode alone takes milliseconds; {:.2} ms is not credible", m.total);
        assert!(m.total < 40.0, "mean latency {:.1} ms on loopback", m.total);
        assert!(s.total_p95_ms < 60.0, "p95 latency {:.1} ms on loopback", s.total_p95_ms);
        assert!(m.network < 10.0, "loopback network stage {:.2} ms", m.network);
        assert!(m.encode_wait < 3.0 && m.decode_wait < 3.0, "no queueing in steady state (waits {:.2} / {:.2} ms)", m.encode_wait, m.decode_wait);
        assert!((s.received_fps - fps as f32).abs() < fps as f32 * 0.1, "received {:.1} fps", s.received_fps);
    }
    // What is timed here: synthetic source → hardware encode → loopback QUIC →
    // hardware decode → this test's presenter callback (which reads the
    // barcode; the real presenter does a Core Animation transaction instead).
    let last = &steady.last().unwrap().0;
    eprintln!("{codec:?}/{rate_control:?} {}x{}@{fps}: {last}", size.0, size.1);

    // The host saw the same session.
    {
        let status = host.status.lock();
        let client = status.client.as_ref().expect("host reports a connected client");
        assert_eq!(client.name, "e2e-test");
        assert_eq!((client.width, client.height), size);
        assert!(client.fps > fps as f32 * 0.8, "host measured {:.1} fps", client.fps);
        assert!(client.latency_ms > 1.0, "the client's latency report reached the host");
    }

    session.shutdown().await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn h264_low_latency_1080p60() {
    stream_and_check(Codec::H264, RateControl::LowLatency, (1920, 1080), 60).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn h264_classic_720p60() {
    stream_and_check(Codec::H264, RateControl::Classic, (1280, 720), 60).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn hevc_1080p60() {
    stream_and_check(Codec::Hevc, RateControl::LowLatency, (1920, 1080), 60).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn h264_720p120() {
    stream_and_check(Codec::H264, RateControl::LowLatency, (1280, 720), 120).await;
}

/// Drops every datagram for which `should_drop(header)` is true.
fn drop_when(should_drop: impl Fn(&FragHeader) -> bool + Send + Sync + 'static) -> Option<DatagramFilter> {
    Some(Arc::new(move |dgram: &[u8]| FragHeader::parse(dgram).is_ok_and(|(h, _)| should_drop(&h))))
}

/// A whole frame vanishes in transit. The client must notice, ask for a
/// keyframe, and carry on — not decode garbage, and not freeze.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_lost_frame_is_recovered_with_one_keyframe() {
    let _exclusive = ONE_STREAM_AT_A_TIME.lock().await;
    let host = start_host(RateControl::LowLatency, (1280, 720), None);
    let recorder = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.drop_datagram = drop_when(|h| h.frame_id == 90);
    let (session, events) = connect(cfg, &recorder).await;

    tokio::time::sleep(Duration::from_secs(3)).await;
    let ids: Vec<u32> = recorder.snapshot().into_iter().map(|i| i.expect("every presented frame is a real, undamaged picture")).collect();

    assert_eq!(session.keyframes_decoded(), 2, "the start-up keyframe plus exactly one recovery keyframe");
    assert!(session.keyframe_requests() >= 1);
    let lost: u32 = events.lock().unwrap().iter().map(|e| if let Event::Stats { lost, .. } = e { *lost } else { 0 }).sum();
    assert!((1..=12).contains(&lost), "the dropped frame and the few that depended on it: {lost}");
    // The picture kept moving: frames from well after the loss were shown...
    assert!(ids.len() > 150, "{} frames presented in 3 s despite the loss", ids.len());
    assert!(ids.windows(2).all(|w| w[1] > w[0]), "never out of order, never a stale frame after the recovery");
    // ...and the hole in the sequence is small (a few frames, not a freeze).
    let biggest_gap = ids.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(biggest_gap <= 15, "the picture froze for {biggest_gap} frames around the loss");

    session.shutdown().await;
    host.stop().await;
}

/// The frame is lost, *and then the keyframe sent to recover is damaged too*.
/// Requests must continue until a keyframe actually gets through.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_lost_recovery_keyframe_is_requested_again() {
    let _exclusive = ONE_STREAM_AT_A_TIME.lock().await;
    let host = start_host(RateControl::LowLatency, (1280, 720), None);
    let recorder = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    // The first keyframe after frame 90 (i.e. the recovery keyframe) loses one
    // fragment; whatever keyframe comes after that is left alone.
    let damaged_keyframe = AtomicU32::new(u32::MAX);
    cfg.drop_datagram = drop_when(move |h| {
        if h.frame_id == 90 {
            return true;
        }
        if h.is_keyframe() && h.frame_id > 90 {
            let target = damaged_keyframe.load(Ordering::Relaxed);
            if target == u32::MAX {
                damaged_keyframe.store(h.frame_id, Ordering::Relaxed);
            }
            return damaged_keyframe.load(Ordering::Relaxed) == h.frame_id && h.frag_index == 0;
        }
        false
    });
    let (session, _events) = connect(cfg, &recorder).await;

    tokio::time::sleep(Duration::from_secs(3)).await;
    let ids: Vec<u32> = recorder.snapshot().into_iter().map(|i| i.expect("no damaged picture is ever shown")).collect();

    assert_eq!(session.keyframes_decoded(), 2, "start-up + the second recovery keyframe (the damaged one is never decoded)");
    assert!(session.keyframe_requests() >= 2, "asked again after the first recovery keyframe failed ({} requests)", session.keyframe_requests());
    assert!(ids.len() > 120, "{} frames presented in 3 s", ids.len());
    assert!(ids.windows(2).all(|w| w[1] > w[0]));
    // Recovery took two round trips instead of one, but it is still a blip.
    let biggest_gap = ids.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(biggest_gap <= 40, "the picture froze for {biggest_gap} frames");
    // And it is live again at the end.
    let before = recorder.snapshot().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(recorder.snapshot().len() > before + 10);

    session.shutdown().await;
    host.stop().await;
}

/// The hardest case for a change-driven stream: the last frames before the
/// screen goes static are lost *entirely*. Nothing else will ever arrive to
/// reveal the gap, and the host will produce nothing more on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn frames_lost_just_before_the_screen_goes_static_are_recovered() {
    let _exclusive = ONE_STREAM_AT_A_TIME.lock().await;
    const SOURCE_FRAMES: u32 = 120; // two seconds of activity, then a static screen
    let host = start_host(RateControl::LowLatency, (1280, 720), Some(SOURCE_FRAMES));
    let recorder = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    // From 1.5 s in, every P-frame is lost: the tail of the activity never
    // arrives. Keyframes get through.
    let started = Instant::now();
    let blackout = Arc::new(AtomicBool::new(false));
    let saw_blackout = blackout.clone();
    cfg.drop_datagram = drop_when(move |h| {
        let dropping = started.elapsed() > Duration::from_millis(1_500) && !h.is_keyframe();
        if dropping {
            saw_blackout.store(true, Ordering::Relaxed);
        }
        dropping
    });
    let (session, _events) = connect(cfg, &recorder).await;

    // The final picture of the source must end up on screen.
    let final_index = SOURCE_FRAMES - 1;
    let shown = eventually(Duration::from_secs(6), || recorder.last_index() == Some(final_index)).await;
    assert!(blackout.load(Ordering::Relaxed), "the test must actually have dropped the tail");
    assert!(
        shown,
        "the last frame before the screen went static was never shown (stuck at {:?}, wanted {final_index}; {} keyframes, {} requests)",
        recorder.last_index(),
        session.keyframes_decoded(),
        session.keyframe_requests()
    );
    assert!(session.keyframes_decoded() >= 2, "it can only have arrived as a keyframe");
    assert!(session.keyframe_requests() >= 1);
    // Nothing more happens afterwards: no keyframe storm on a static screen.
    let (keyframes, requests) = (session.keyframes_decoded(), session.keyframe_requests());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(session.keyframes_decoded(), keyframes, "no further keyframes once the picture is correct");
    assert_eq!(session.keyframe_requests(), requests);
    assert_eq!(recorder.last_index(), Some(final_index));

    session.shutdown().await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn authentication_is_enforced() {
    let host = start_host(RateControl::LowLatency, (1280, 720), None);

    // Wrong token: refused, with the reason.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.token = "ffffffffffffffffffffffffffffffff".into();
    let err = Session::connect(cfg, Box::new(Recorder::default()), |_| {}).await.err().expect("wrong token");
    assert!(format!("{err:#}").contains("invalid pairing token"), "{err:#}");

    // Wrong pinned fingerprint: the TLS handshake itself fails, so the token
    // (sent only after the handshake) never leaves the client.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.pin = Identity::generate().unwrap().fingerprint();
    let err = Session::connect(cfg, Box::new(Recorder::default()), |_| {}).await.err().expect("wrong pin");
    assert!(format!("{err:#}").contains("does not match the pinned fingerprint"), "{err:#}");

    assert!(host.status.lock().client.is_none(), "no session was ever started");
    host.stop().await;
}

/// First contact: the fingerprint is learned by a probe that carries no token
/// (it has no token parameter at all), and only a later, pinned connection
/// authenticates. However long the human takes in between does not matter.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn first_contact_survives_a_slow_human() {
    let host = start_host(RateControl::LowLatency, (1280, 720), None);
    let tuning = Tuning::default();

    let seen = probe_host(host.addr, &tuning).await.expect("probe");
    assert_eq!(seen, host.fingerprint, "the user is shown the host's real fingerprint");
    assert!(host.status.lock().client.is_none(), "a probe is not a session");

    // The user reads the fingerprint aloud, compares it, makes tea... longer
    // than the host's handshake deadline for unauthenticated connections.
    tokio::time::sleep(opensky_host::server::HANDSHAKE_TIMEOUT + Duration::from_secs(1)).await;
    assert!(host.status.lock().client.is_none());

    // Approval: connect with the confirmed fingerprint pinned.
    let recorder = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.pin = seen;
    let (session, _) = connect(cfg, &recorder).await;
    assert!(eventually(Duration::from_secs(3), || recorder.snapshot().len() > 30).await, "video flows after the slow confirmation");

    // Refusal is simply never making the second connection; and a host that
    // changed identity in the meantime is caught by the pin.
    session.shutdown().await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_new_client_takes_over_the_session() {
    let host = start_host(RateControl::LowLatency, (1280, 720), None);
    let (first, first_events) = connect(client_config(&host, Codec::H264, 60), &Recorder::default()).await;
    assert!(eventually(Duration::from_secs(3), || first.frames_presented() > 10).await);

    let second_rec = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.client_name = "second".into();
    let (second, _) = connect(cfg, &second_rec).await;

    // The first session is told it is over...
    let reason = tokio::time::timeout(Duration::from_secs(3), first.closed()).await.expect("first session closed");
    assert!(reason.contains("session ended"), "{reason}");
    let notified = eventually(Duration::from_secs(2), || first_events.lock().unwrap().iter().any(|e| matches!(e, Event::Closed { .. }))).await;
    assert!(notified, "the UI is told the session closed");
    // ...and the second gets a fresh stream that starts with a decodable keyframe.
    assert!(eventually(Duration::from_secs(3), || second.frames_presented() > 30).await, "{} frames", second.frames_presented());
    assert!(second_rec.snapshot().iter().all(|i| i.is_some()));
    assert_eq!(host.status.lock().client.as_ref().unwrap().name, "second");

    second.shutdown().await;
    first.shutdown().await;
    host.stop().await;
}

/// Input really arrives at the host, in order, while video runs at full rate.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn input_reaches_the_host_in_order() {
    let host = start_host(RateControl::LowLatency, (1280, 720), None);
    let (session, _) = connect(client_config(&host, Codec::H264, 60), &Recorder::default()).await;
    // Guard rail: this test sends a real key press and a real drag. They must
    // only ever be observed, never injected, whatever permissions the test
    // process happens to have.
    assert!(!session.info.input_enabled, "the test host must not inject input into the real desktop");
    assert!(eventually(Duration::from_secs(3), || session.frames_presented() > 10).await);
    let before = session.frames_presented();

    let down = InputEvent::MouseButton { button: MouseButton::Left, pressed: true, x: 0.25, y: 0.25 };
    let up = InputEvent::MouseButton { button: MouseButton::Left, pressed: false, x: 0.75, y: 0.5 };
    let key_down = InputEvent::Key { usage: 0x04, pressed: true };
    let key_up = InputEvent::Key { usage: 0x04, pressed: false };
    session.send_input(key_down);
    session.send_input(down);
    for i in 0..=500u32 {
        // A drag from (0.25, 0.25) to (0.75, 0.5).
        let t = i as f32 / 500.0;
        session.send_input(InputEvent::MouseMove { x: 0.25 + 0.5 * t, y: 0.25 + 0.25 * t });
    }
    session.send_input(up);
    session.send_input(key_up);
    // Hostile or nonsensical input must be survivable (the host validates it).
    session.send_input(InputEvent::MouseMove { x: f32::NAN, y: f32::INFINITY });
    session.send_input(InputEvent::Key { usage: 0xFFFF, pressed: true });
    session.send_input(InputEvent::Scroll { dx: 0.0, dy: -3.0, precise: false });

    let received = |host: &Host| host.input.lock().unwrap().clone();
    assert!(eventually(Duration::from_secs(3), || received(&host).last() == Some(&InputEvent::Scroll { dx: 0.0, dy: -3.0, precise: false })).await, "input never arrived");
    let events = received(&host);
    let position = |wanted: &InputEvent| events.iter().position(|e| e == wanted).unwrap_or_else(|| panic!("{wanted:?} never reached the host"));
    // Discrete events arrive exactly once each, in the order they were made.
    let (kd, md, mu, ku) = (position(&key_down), position(&down), position(&up), position(&key_up));
    assert!(kd < md && md < mu && mu < ku, "order was key↓@{kd} button↓@{md} button↑@{mu} key↑@{ku}");
    for unique in [&key_down, &down, &up, &key_up] {
        assert_eq!(events.iter().filter(|e| e == &unique).count(), 1);
    }
    // The drag happened between press and release, ended exactly where the
    // user ended it, and stale positions may have been dropped but none invented.
    let moves: Vec<(f32, f32)> = events[md..mu].iter().filter_map(|e| if let InputEvent::MouseMove { x, y } = e { Some((*x, *y)) } else { None }).collect();
    assert!(!moves.is_empty() && moves.len() <= 501, "{} moves delivered for 501 sent", moves.len());
    assert_eq!(*moves.last().unwrap(), (0.75, 0.5), "the final pointer position is the real one");
    assert!(moves.windows(2).all(|w| w[1].0 >= w[0].0), "positions arrive in the order they happened");

    // Releasing everything arrives too, and video never stalled meanwhile.
    session.send_input(InputEvent::ReleaseAll);
    assert!(eventually(Duration::from_secs(3), || received(&host).last() == Some(&InputEvent::ReleaseAll)).await);
    assert!(eventually(Duration::from_secs(2), || session.frames_presented() > before + 20).await, "video kept flowing");
    assert!(host.status.lock().client.is_some(), "the session survived hostile input");

    // An orderly shutdown delivers one last ReleaseAll before disconnecting.
    let count = received(&host).len();
    session.shutdown().await;
    assert!(eventually(Duration::from_secs(2), || received(&host).len() > count).await, "shutdown's ReleaseAll was delivered");
    assert_eq!(received(&host).last(), Some(&InputEvent::ReleaseAll));
    host.stop().await;
}

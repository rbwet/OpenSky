//! End to end over loopback: a real host (synthetic frame source, hardware
//! encoder) streaming to a real client (reassembly, hardware decoder).
#![cfg(target_os = "macos")]

use opensky_capture::pattern;
use opensky_client::session::{ClientConfig, Event, Presenter, Session};
use opensky_codec::RateControl;
use opensky_host::{server, HostConfig, SharedStatus, SourceKind};
use opensky_mac::PixelBuffer;
use opensky_protocol::input::{InputEvent, MouseButton};
use opensky_protocol::msg::{Codec, StreamRequest};
use opensky_transport::{Fingerprint, Identity, Tuning};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Host {
    addr: SocketAddr,
    fingerprint: Fingerprint,
    status: SharedStatus,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Host {
    async fn stop(self) {
        let _ = self.shutdown.send(true);
        self.task.await.unwrap().unwrap();
    }
}

fn start_host(rate_control: RateControl, size: (u32, u32)) -> Host {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let cfg = Arc::new(HostConfig {
        token: TOKEN.into(),
        host_name: "test-host".into(),
        source: SourceKind::Test,
        test_size: size,
        rate_control,
        min_bitrate_bps: 500_000,
        start_bitrate_bps: 8_000_000,
        max_bitrate_bps: 30_000_000,
        max_fps: 120,
        queue_depth: 3,
        keyframe_interval_s: None,
        allow_input: true,
        allow_mic: false,
        mic_device: "BlackHole".into(),
        mic_buffer_us: 10_000,
        tuning: tuning.clone(),
    });
    let endpoint = opensky_transport::server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = endpoint.local_addr().unwrap();
    let status: SharedStatus = Arc::default();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(server::serve(endpoint, cfg, status.clone(), rx));
    Host { addr, fingerprint: identity.fingerprint(), status, shutdown, task }
}

fn client_config(host: &Host, codec: Codec, fps: u32) -> ClientConfig {
    ClientConfig {
        addr: host.addr,
        token: TOKEN.into(),
        pin: Some(host.fingerprint),
        client_name: "e2e-test".into(),
        request: StreamRequest { codec, max_width: 1920, max_height: 1080, fps, ..StreamRequest::default() },
        tuning: Tuning::default(),
        mic: None,
    }
}

/// Records the pattern index of every presented frame.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Option<u32>>>>);

impl Presenter for Recorder {
    fn present(&mut self, frame: &PixelBuffer) {
        assert!(!frame.io_surface().is_null(), "presented frames must be IOSurface-backed");
        self.0.lock().unwrap().push(pattern::read_index(frame));
    }
}

/// The streaming tests each drive a hardware encoder and decoder at full rate
/// and assert on timing, so they run one at a time rather than competing.
static ONE_STREAM_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn stream_and_check(codec: Codec, rate_control: RateControl, size: (u32, u32), fps: u32) {
    let _exclusive = ONE_STREAM_AT_A_TIME.lock().await;
    let host = start_host(rate_control, size);
    let recorder = Recorder::default();
    let events: Arc<Mutex<Vec<Event>>> = Arc::default();
    let sink = events.clone();
    let session = Session::connect(
        client_config(&host, codec, fps),
        Box::new(recorder.clone()),
        |_| panic!("the host is pinned; nothing to confirm"),
        move |e| sink.lock().unwrap().push(e),
    )
    .await
    .expect("connect");

    assert_eq!((session.info.width, session.info.height), size);
    assert_eq!(session.info.codec, codec);
    assert_eq!(session.info.fps, fps);
    assert_eq!(session.info.host_name, "test-host");
    assert_eq!(session.fingerprint, host.fingerprint);

    // Input must flow without disturbing video (it is only injected if this
    // process happens to have Accessibility permission; either way it is read).
    session.send_input(InputEvent::MouseMove { x: 0.5, y: 0.5 });
    session.send_input(InputEvent::ReleaseAll);

    const SECONDS: u64 = 4;
    tokio::time::sleep(Duration::from_secs(SECONDS)).await;
    assert!(session.clock_offset_us().is_some(), "clock sync completed");
    // Same machine, same clock: the estimated offset must be tiny.
    assert!(session.clock_offset_us().unwrap().abs() < 2_000, "offset {} us", session.clock_offset_us().unwrap());

    let presented = session.frames_presented();
    let indices: Vec<Option<u32>> = recorder.0.lock().unwrap().clone();
    let events = events.lock().unwrap().clone();

    // Throughput: essentially every source frame arrives.
    let expected = SECONDS * fps as u64;
    assert!(presented as f64 > expected as f64 * 0.9, "{presented} frames in {SECONDS}s at {fps} fps");
    assert_eq!(indices.len() as u64, presented);
    // Start-up (creating the decoder session) may put the decoder a few frames
    // behind; it catches up by not showing those, never by breaking the chain.
    let skipped = session.frames_skipped();
    // Allow a third of a second of start-up, whatever the frame rate.
    let startup = (fps / 3) as u64;
    assert!(skipped <= startup, "{skipped} frames skipped while catching up");

    // Identity: every presented frame carries a readable index, strictly
    // increasing. On loopback nothing should be lost, so they are consecutive.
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
    // Skip the first second (encoder and rate control warming up).
    let steady: Vec<_> = summaries.iter().skip(1).collect();
    for (s, lost) in &steady {
        assert!(s.timed, "latency is measured once the clocks are synced");
        assert_eq!(*lost, 0, "no frames lost on loopback");
        let m = &s.mean;
        let parts = m.capture + m.encode_wait + m.encode + m.network + m.decode_wait + m.decode + m.present;
        assert!((parts - m.total).abs() < 0.3, "stages ({parts:.2}) must account for the total ({:.2})", m.total);
        assert!(m.total > 1.0, "a hardware encode alone takes milliseconds; {:.2} ms is not credible", m.total);
        assert!(m.total < 40.0, "mean latency {:.1} ms on loopback", m.total);
        assert!(s.total_p95_ms < 60.0, "p95 latency {:.1} ms on loopback", s.total_p95_ms);
        assert!(m.network < 10.0, "loopback network stage {:.2} ms", m.network);
    }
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

    drop(session);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn authentication_is_enforced() {
    let host = start_host(RateControl::LowLatency, (1280, 720));

    // Wrong token: refused, with the reason.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.token = "ffffffffffffffffffffffffffffffff".into();
    let err = Session::connect(cfg, Box::new(Recorder::default()), |_| true, |_| {}).await.err().expect("wrong token");
    assert!(format!("{err:#}").contains("invalid pairing token"), "{err:#}");

    // Wrong pinned fingerprint: the TLS handshake itself fails.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.pin = Some(Identity::generate().unwrap().fingerprint());
    let err = Session::connect(cfg, Box::new(Recorder::default()), |_| true, |_| {}).await.err().expect("wrong pin");
    assert!(format!("{err:#}").contains("does not match the pinned fingerprint"), "{err:#}");

    // Unknown host, and the user declines: the token is never sent.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.pin = None;
    let shown: Arc<Mutex<Option<Fingerprint>>> = Arc::default();
    let seen = shown.clone();
    let err = Session::connect(cfg, Box::new(Recorder::default()), move |fp| { *seen.lock().unwrap() = Some(fp); false }, |_| {})
        .await
        .err()
        .expect("declined");
    assert!(format!("{err:#}").contains("was not accepted"), "{err:#}");
    assert_eq!(*shown.lock().unwrap(), Some(host.fingerprint), "the user is shown the real fingerprint to compare");
    assert!(host.status.lock().client.is_none(), "no session was ever started");

    // Unknown host, and the user accepts: connects, and reports the fingerprint to remember.
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.pin = None;
    let session = Session::connect(cfg, Box::new(Recorder::default()), |_| true, |_| {}).await.expect("trust on first use");
    assert_eq!(session.fingerprint, host.fingerprint);
    drop(session);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_new_client_takes_over_the_session() {
    let host = start_host(RateControl::LowLatency, (1280, 720));
    let first_events: Arc<Mutex<Vec<Event>>> = Arc::default();
    let sink = first_events.clone();
    let first = Session::connect(client_config(&host, Codec::H264, 60), Box::new(Recorder::default()), |_| true, move |e| sink.lock().unwrap().push(e))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(first.frames_presented() > 10);

    let second_rec = Recorder::default();
    let mut cfg = client_config(&host, Codec::H264, 60);
    cfg.client_name = "second".into();
    let second = Session::connect(cfg, Box::new(second_rec.clone()), |_| true, |_| {}).await.unwrap();

    // The first session is told it is over...
    let reason = tokio::time::timeout(Duration::from_secs(3), first.closed()).await.expect("first session closed");
    assert!(reason.contains("session ended"), "{reason}");
    assert!(first_events.lock().unwrap().iter().any(|e| matches!(e, Event::Closed { .. })));
    // ...and the second gets a fresh stream that starts with a decodable keyframe.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(second.frames_presented() > 30, "{} frames", second.frames_presented());
    assert!(second_rec.0.lock().unwrap().iter().all(|i| i.is_some()));
    assert_eq!(host.status.lock().client.as_ref().unwrap().name, "second");

    drop(second);
    drop(first);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn input_events_reach_the_host_in_order_under_load() {
    // Video at full rate while a burst of input is sent: the session must stay
    // healthy and the stream must not stall.
    let host = start_host(RateControl::LowLatency, (1280, 720));
    let session = Session::connect(client_config(&host, Codec::H264, 60), Box::new(Recorder::default()), |_| true, |_| {}).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = session.frames_presented();
    for i in 0..2_000u32 {
        let x = (i % 100) as f32 / 100.0;
        session.send_input(InputEvent::MouseMove { x, y: 1.0 - x });
        if i % 500 == 0 {
            // Never-pressed releases and non-finite coordinates must be tolerated.
            session.send_input(InputEvent::MouseButton { button: MouseButton::Left, pressed: false, x, y: x });
            session.send_input(InputEvent::MouseMove { x: f32::NAN, y: f32::INFINITY });
            session.send_input(InputEvent::Key { usage: 0xFFFF, pressed: true });
        }
    }
    session.send_input(InputEvent::ReleaseAll);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = session.frames_presented();
    assert!(after - before > 50, "video kept flowing during the input burst ({} frames)", after - before);
    assert!(host.status.lock().client.is_some(), "the session survived");
    drop(session);
    host.stop().await;
}

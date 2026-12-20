//! End-to-end transport tests over the loopback interface.

use opensky_protocol::msg::{ClientMsg, Codec, HostMsg, StreamRequest};
use opensky_protocol::reassembly::{Output, Reassembler};
use opensky_protocol::wire::{parse_frame, FrameMeta};
use opensky_transport::{connect, read_msg, server_endpoint, write_msg, Fingerprint, Identity, Tuning, VideoSender};

fn meta() -> FrameMeta {
    FrameMeta {
        codec: Codec::H264,
        width: 1280,
        height: 720,
        display_us: 1_000,
        captured_delta_us: 10,
        encode_start_delta_us: 20,
        encode_end_delta_us: 30,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_connection_carries_frames_and_messages() {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();

    // Host side: answer a Hello, then send a large keyframe and a small P-frame.
    let host_tuning = tuning.clone();
    let host = tokio::spawn(async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let hello: ClientMsg = read_msg(&mut recv).await.unwrap().unwrap();
        assert!(matches!(hello, ClientMsg::Hello { ref token, .. } if token.expose() == "t0ken"));
        write_msg(&mut send, &HostMsg::Pong { client_us: 1, host_us: 2 }).await.unwrap();

        let (mut sender, monitor) = VideoSender::new(conn.clone());
        assert_eq!(monitor.last_frame_id(), None);
        assert_eq!(monitor.backlog(), 0, "an empty queue reports no backlog");
        assert!(monitor.capacity() > host_tuning.datagram_send_buffer * 9 / 10);

        // A frame larger than the whole queue can never be sent. That is
        // reported as such (not as transient congestion), nothing is queued
        // and no frame id is consumed.
        let huge = vec![0u8; host_tuning.datagram_send_buffer + 1];
        let err = sender.send(&meta(), true, &[&[0x67, 1, 2, 3], &[0x68, 2]], &huge).unwrap_err();
        assert!(matches!(err, opensky_transport::SendError::ExceedsCapacity { .. }), "{err}");
        assert!(err.nothing_sent());
        assert_eq!(monitor.last_frame_id(), None);
        assert_eq!(monitor.backlog(), 0);

        let key: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let key: Vec<u8> = [&(key.len() as u32 - 4).to_be_bytes()[..], &[0x65], &key[5..]].concat();
        let sent = sender.send(&meta(), true, &[&[0x67, 1, 2, 3], &[0x68, 3]], &key).unwrap();
        assert_eq!(sent.frame_id, 0);
        assert!(sent.datagrams > 100, "200 kB must span many datagrams, got {}", sent.datagrams);
        let p: Vec<u8> = [&896u32.to_be_bytes()[..], &[0x41], &[7u8; 895]].concat();
        let sent = sender.send(&meta(), false, &[], &p).unwrap();
        assert_eq!((sent.frame_id, sent.datagrams), (1, 1));
        assert_eq!(monitor.last_frame_id(), Some(1));
        // The queue drains back to exactly empty once everything is on the wire.
        let mut waited = 0;
        while monitor.backlog() != 0 && waited < 200 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            waited += 1;
        }
        assert_eq!(monitor.backlog(), 0, "backlog returns to zero after draining");
        // Keep the connection up until the client is done.
        let _ = read_msg::<ClientMsg>(&mut recv).await;
        (key, p)
    });

    let (_endpoint, conn, seen) = connect(addr, Some(identity.fingerprint()), &tuning).await.unwrap();
    assert_eq!(seen, identity.fingerprint());
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = ClientMsg::Hello {
        version: opensky_protocol::PROTOCOL_VERSION,
        token: "t0ken".into(),
        client_name: "test".into(),
        request: StreamRequest::default(),
    };
    write_msg(&mut send, &hello).await.unwrap();
    assert_eq!(read_msg::<HostMsg>(&mut recv).await.unwrap(), Some(HostMsg::Pong { client_us: 1, host_us: 2 }));

    let mut reasm = Reassembler::new(200_000, 150_000, 0);
    let mut frames = Vec::new();
    while frames.len() < 2 {
        let dgram = tokio::time::timeout(std::time::Duration::from_secs(5), conn.read_datagram())
            .await
            .expect("datagrams arrive on loopback")
            .unwrap();
        if let Some(Output::Frame { frame_id, keyframe, payload }) = reasm.push(&dgram, 0).unwrap() {
            frames.push((frame_id, keyframe, payload));
        }
    }
    write_msg(&mut send, &ClientMsg::Bye).await.unwrap();
    let (key, p) = host.await.unwrap();

    let (id0, key0, payload0) = &frames[0];
    assert_eq!((*id0, *key0), (0, true));
    let parsed = parse_frame(payload0).unwrap();
    assert_eq!(parsed.meta, meta());
    assert_eq!(parsed.param_sets, vec![&[0x67u8, 1, 2, 3][..], &[0x68u8, 3][..]]);
    assert_eq!(parsed.data, &key[..]);

    let (id1, key1, payload1) = &frames[1];
    assert_eq!((*id1, *key1), (1, false));
    let parsed = parse_frame(payload1).unwrap();
    assert!(parsed.param_sets.is_empty());
    assert_eq!(parsed.data, &p[..]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_fingerprint_is_refused() {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();
    let host = tokio::spawn(async move {
        // The handshake must fail on the server side too.
        match server.accept().await {
            Some(incoming) => incoming.await.is_err(),
            None => true,
        }
    });

    let other = Identity::generate().unwrap();
    let err = connect(addr, Some(other.fingerprint()), &tuning).await.map(|_| ()).expect_err("must not connect");
    let text = format!("{err:#}");
    assert!(text.contains("does not match the pinned fingerprint"), "{text}");
    assert!(text.contains(&identity.fingerprint().to_hex()), "reports what the host presented");
    assert!(host.await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_on_first_use_reports_the_fingerprint() {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();
    let host = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
    let (_ep, _conn, seen): (_, _, Fingerprint) = connect(addr, None, &tuning).await.unwrap();
    assert_eq!(seen, identity.fingerprint());
    drop(host.await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_message_is_rejected() {
    let identity = Identity::generate().unwrap();
    let tuning = Tuning::default();
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();
    let host = tokio::spawn(async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let (_send, mut recv) = conn.accept_bi().await.unwrap();
        read_msg::<ClientMsg>(&mut recv).await
    });
    let (_ep, conn, _) = connect(addr, Some(identity.fingerprint()), &tuning).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    // Claim a 1 GiB message.
    send.write_all(&(1u32 << 30).to_le_bytes()).await.unwrap();
    send.write_all(&[0u8; 16]).await.unwrap();
    let result = host.await.unwrap();
    assert!(matches!(result, Err(opensky_transport::FramingError::TooLarge(_))), "{result:?}");
}

/// Admission control under sustained pressure: the host offers frames far
/// faster than a small send queue can drain. Some are refused — and every frame
/// that was *accepted* must reach the client complete. If admission ever let a
/// frame in that did not fit, QUIC would evict older queued datagrams and an
/// accepted frame would arrive with fragments missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_frames_are_never_evicted_under_pressure() {
    const FRAMES: u32 = 40;
    const FRAME_LEN: usize = 30_000;
    let identity = Identity::generate().unwrap();
    // A queue with room for just two frames. Offering frames back to back
    // (microseconds apart) outruns any drain, so the third is refused.
    let tuning = Tuning { datagram_send_buffer: 72 * 1024, ..Tuning::default() };
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();

    /// A keyframe whose content identifies it: every slice byte is `seed`.
    fn frame(seed: u8) -> Vec<u8> {
        [&(FRAME_LEN as u32 - 4).to_be_bytes()[..], &[0x65], &vec![seed; FRAME_LEN - 5]].concat()
    }

    let client_tuning = tuning.clone();
    let pin = identity.fingerprint();
    let client = tokio::spawn(async move {
        let (_ep, conn, _) = connect(addr, Some(pin), &client_tuning).await.unwrap();
        // A generous stall deadline: this test is about eviction, not timing.
        let mut reasm = Reassembler::new(5_000_000, 5_000_000, 0);
        let mut delivered: Vec<(u32, Vec<u8>)> = Vec::new();
        while let Ok(dgram) = conn.read_datagram().await {
            if let Some(Output::Frame { frame_id, payload, .. }) = reasm.push(&dgram, 0).unwrap() {
                delivered.push((frame_id, payload));
            }
        }
        (delivered, reasm.stats())
    });

    let conn = server.accept().await.unwrap().await.unwrap();
    let (mut sender, monitor) = VideoSender::new(conn.clone());
    let mut accepted: Vec<(u32, u8)> = Vec::new();
    let mut refusals = 0u32;
    let mut offered = 0u32;
    let mut peak_backlog = 0usize;
    // Keep going until enough frames got through *and* refusal was exercised.
    while (accepted.len() as u32) < FRAMES || refusals == 0 {
        let seed = (offered % 251) as u8;
        offered += 1;
        assert!(offered < 100_000, "accepted {}, refused {refusals} after {offered} offers", accepted.len());
        match sender.send(&meta(), true, &[&[0x67, 1, 2, 3], &[0x68, 2]], &frame(seed)) {
            Ok(sent) => {
                assert_eq!(sent.frame_id, accepted.len() as u32, "refused frames consume no ids");
                accepted.push((sent.frame_id, seed));
                peak_backlog = peak_backlog.max(monitor.backlog());
            }
            Err(e) => {
                assert!(matches!(e, opensky_transport::SendError::WouldOverflow { .. }), "{e}");
                assert!(e.nothing_sent());
                refusals += 1;
                // Give the queue a moment to drain, then offer the next frame.
                tokio::time::sleep(std::time::Duration::from_micros(200)).await;
            }
        }
    }
    assert!(peak_backlog > FRAME_LEN, "more than one frame was queued at once (peak backlog {peak_backlog})");
    let frames = accepted.len() as u32;

    // Let everything reach the client, then close so its read loop ends.
    let mut waited = 0;
    while monitor.backlog() != 0 && waited < 1_000 {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        waited += 1;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    conn.close(0u32.into(), b"done");
    let (delivered, stats) = client.await.unwrap();

    // Every accepted frame arrived, whole, with the content it was sent with.
    assert_eq!(delivered.len(), accepted.len(), "accepted {} frames but {} arrived intact ({stats:?})", accepted.len(), delivered.len());
    for ((id, payload), (sent_id, seed)) in delivered.iter().zip(&accepted) {
        assert_eq!(id, sent_id);
        let parsed = parse_frame(payload).unwrap();
        assert_eq!(parsed.data.len(), FRAME_LEN);
        assert!(parsed.data[5..].iter().all(|b| b == seed), "frame {id} carries another frame's bytes");
    }
    assert_eq!(stats.frames_lost, 0);
    assert_eq!(stats.fragments_invalid, 0);

    // After close, sends fail cleanly without consuming ids.
    let err = sender.send(&meta(), false, &[], &[0, 0, 0, 2, 0x41, 1]).unwrap_err();
    assert!(matches!(err, opensky_transport::SendError::Unavailable), "{err}");
    assert_eq!(monitor.last_frame_id(), Some(frames - 1));
}

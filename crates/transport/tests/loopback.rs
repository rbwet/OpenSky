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
        let err = sender.send(&meta(), true, &[&[0x67, 1], &[0x68, 2]], &huge).unwrap_err();
        assert!(matches!(err, opensky_transport::SendError::ExceedsCapacity { .. }), "{err}");
        assert!(err.nothing_sent());
        assert_eq!(monitor.last_frame_id(), None);
        assert_eq!(monitor.backlog(), 0);

        let key: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let key: Vec<u8> = [&(key.len() as u32 - 4).to_be_bytes()[..], &[0x65], &key[5..]].concat();
        let sent = sender.send(&meta(), true, &[&[0x67, 1, 2], &[0x68, 3]], &key).unwrap();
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
    assert_eq!(parsed.param_sets, vec![&[0x67u8, 1, 2][..], &[0x68u8, 3][..]]);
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

/// When the queue cannot take a whole frame, the frame is refused outright
/// rather than letting QUIC evict older datagrams (possibly its own fragments).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_that_does_not_fit_right_now_is_refused_whole() {
    let identity = Identity::generate().unwrap();
    // A small queue so it is easy to fill.
    let tuning = Tuning { datagram_send_buffer: 64 * 1024, ..Tuning::default() };
    let server = server_endpoint("127.0.0.1:0".parse().unwrap(), &identity, &tuning).unwrap();
    let addr = server.local_addr().unwrap();
    let client_tuning = tuning.clone();
    // The client never reads datagrams; it only keeps the connection open.
    let client = tokio::spawn(async move {
        let (_ep, conn, _) = connect(addr, Some(identity.fingerprint()), &client_tuning).await.unwrap();
        conn.closed().await;
    });

    let conn = server.accept().await.unwrap().await.unwrap();
    let (mut sender, monitor) = VideoSender::new(conn.clone());
    let frame = |len: usize, idr: bool| -> Vec<u8> {
        [&(len as u32 - 4).to_be_bytes()[..], &[if idr { 0x65 } else { 0x41 }], &vec![3u8; len - 5]].concat()
    };

    // Queue frames faster than they can possibly drain until one is refused.
    let big = frame(40_000, true);
    let mut accepted = 0u32;
    let refusal = loop {
        match sender.send(&meta(), true, &[&[0x67, 1], &[0x68, 2]], &big) {
            Ok(sent) => {
                assert_eq!(sent.frame_id, accepted, "ids are consecutive");
                accepted += 1;
                assert!(accepted < 1_000, "the queue never filled");
            }
            Err(e) => break e,
        }
    };
    assert!(matches!(refusal, opensky_transport::SendError::WouldOverflow { .. }), "{refusal}");
    assert!(refusal.nothing_sent());
    assert!(accepted >= 1);
    // The refused frame consumed no id: the next accepted frame continues the sequence.
    assert_eq!(monitor.last_frame_id(), Some(accepted - 1));
    assert!(monitor.backlog() <= monitor.capacity(), "admission never overfills the queue");

    // Once the backlog drains, the same frame is accepted with the next id.
    let mut waited = 0;
    while monitor.backlog() != 0 && waited < 400 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        waited += 1;
    }
    let sent = sender.send(&meta(), true, &[&[0x67, 1], &[0x68, 2]], &big).unwrap();
    assert_eq!(sent.frame_id, accepted);

    conn.close(0u32.into(), b"done");
    let _ = client.await;
    // After close, sends fail cleanly without consuming ids.
    let err = sender.send(&meta(), false, &[], &frame(100, false)).unwrap_err();
    assert!(matches!(err, opensky_transport::SendError::Unavailable), "{err}");
    assert_eq!(monitor.last_frame_id(), Some(accepted));
}

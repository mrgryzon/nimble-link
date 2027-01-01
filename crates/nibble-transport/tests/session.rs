// SPDX-License-Identifier: GPL-3.0-or-later
//! Session layer: Hello exchange, control stream rules, keep-alive, rate limits, close codes
//! (03 §3.5, §3.8, 07 §7.2–7.4).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::BytesMut;
use common::*;
use nibble_crypto::Identity;
use nibble_proto::v1::{
    Capability, CapabilityUpdate, ClipAck, ClipOffer, DeviceInfoUpdate, Error, ErrorCode, Ping,
    Pong, envelope,
};
use nibble_proto::{ControlReader, WireMessage};
use nibble_transport::{CloseCode, SendError, SessionEnd, TransportConfig, TransportEvent};
use tokio::time::{Instant, timeout};

const WAIT: Duration = Duration::from_secs(5);

/// A node and a pinned raw client for it.
async fn node_and_raw(cfg: TransportConfig) -> (Node, Raw) {
    let n = Node::start(cfg).await;
    let id = Identity::generate();
    n.pins.insert(id.public_key());
    n.t.set_peer(id.public_key(), None);
    (n, Raw::new(id))
}

async fn session_down(n: &mut Node) -> SessionEnd {
    n.expect(WAIT, |e| match e {
        TransportEvent::SessionDown { reason, .. } => Some(*reason),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn hello_timeout() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.hello = Duration::from_millis(300);
    let (n, raw) = node_and_raw(cfg).await;
    let conn = raw.session(&n.pk(), n.addr()).await.unwrap();
    let (_send, _recv) = conn.open_bi().await.unwrap();
    assert_eq!(
        close_code(&conn).await,
        Some(CloseCode::HelloTimeout.as_u64())
    );
}

#[tokio::test]
async fn unsupported_version() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.proto_minor = 1;
    cfg.min_proto_minor = 1;
    let (n, raw) = node_and_raw(cfg).await;
    let conn = raw.session(&n.pk(), n.addr()).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    write_env(&mut send, &hello(0)).await;
    assert_eq!(
        close_code(&conn).await,
        Some(CloseCode::UnsupportedVersion.as_u64())
    );
}

#[tokio::test]
async fn effective_minor_is_the_lower_one() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.proto_minor = 3;
    let (mut n, raw) = node_and_raw(cfg).await;
    let conn = raw.session(&n.pk(), n.addr()).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    write_env(&mut send, &hello(1)).await;
    let info = n.session_up(WAIT).await;
    assert_eq!(info.effective_minor, 1);
    assert_eq!(info.hello.proto_minor, 1);
    assert_eq!(info.hello.display_name, "raw");
}

#[tokio::test]
async fn first_message_must_be_hello() {
    let (n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let conn = raw.session(&n.pk(), n.addr()).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    let ping = nibble_proto::v1::Envelope {
        msg_id: 1,
        body: Some(envelope::Body::Ping(Ping { nonce: 7 })),
    };
    write_env(&mut send, &ping).await;
    assert_eq!(
        close_code(&conn).await,
        Some(CloseCode::ProtocolViolation.as_u64())
    );
}

#[tokio::test]
async fn second_hello_is_a_violation() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    s.send_body(hello(0).body.unwrap()).await;
    assert_eq!(
        close_code(&s.conn).await,
        Some(CloseCode::ProtocolViolation.as_u64())
    );
    assert_eq!(
        session_down(&mut n).await,
        SessionEnd::LocalClosed(CloseCode::ProtocolViolation)
    );
}

#[tokio::test]
async fn oversized_frame_closes_with_frame_too_large() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    // A length prefix above the 64 KiB control frame cap.
    let mut buf = BytesMut::new();
    nibble_proto::frame::encode_varint(65_537, &mut buf);
    s.send.write_all(&buf).await.unwrap();
    assert_eq!(
        close_code(&s.conn).await,
        Some(CloseCode::FrameTooLarge.as_u64())
    );
}

#[tokio::test]
async fn control_stream_fin_ends_the_session() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    s.send.finish().unwrap();
    assert_eq!(session_down(&mut n).await, SessionEnd::ControlStreamEnded);
    assert_eq!(close_code(&s.conn).await, Some(CloseCode::NoError.as_u64()));
}

#[tokio::test]
async fn empty_body_gets_error_unsupported() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    write_env(
        &mut s.send,
        &nibble_proto::v1::Envelope {
            msg_id: 9,
            body: None,
        },
    )
    .await;
    let e = s
        .read_until(WAIT, |e| match &e.body {
            Some(envelope::Body::Error(err)) => Some(err.clone()),
            _ => None,
        })
        .await
        .expect("error");
    assert_eq!(e.code, ErrorCode::Unsupported as i32);
    assert_eq!(e.ref_msg_id, 9);
}

#[tokio::test]
async fn ping_pong_and_forwarded_messages() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    let info = n.session_up(WAIT).await;
    s.send_body(envelope::Body::Ping(Ping { nonce: 42 })).await;
    let nonce = s
        .read_until(WAIT, |e| match &e.body {
            Some(envelope::Body::Pong(p)) => Some(p.nonce),
            _ => None,
        })
        .await;
    assert_eq!(nonce, Some(42));
    // Envelopes for the layer above are passed through with their msg_id.
    let id = s
        .send_body(envelope::Body::DeviceInfo(DeviceInfoUpdate {
            display_name: "renamed".into(),
        }))
        .await;
    let (got_id, name) = n
        .expect(WAIT, |e| match e {
            TransportEvent::Message {
                peer,
                msg_id,
                body: envelope::Body::DeviceInfo(d),
            } if *peer == info.peer => Some((*msg_id, d.display_name.clone())),
            _ => None,
        })
        .await;
    assert_eq!((got_id, name.as_str()), (id, "renamed"));
    // Our own Ping is answered by the raw peer.
    let ping_task = {
        let t = n.t.clone();
        let peer = info.peer;
        tokio::spawn(async move { t.ping(peer, WAIT).await })
    };
    let nonce = s
        .read_until(WAIT, |e| match &e.body {
            Some(envelope::Body::Ping(p)) => Some(p.nonce),
            _ => None,
        })
        .await
        .unwrap();
    s.send_body(envelope::Body::Pong(nibble_proto::v1::Pong { nonce }))
        .await;
    ping_task.await.unwrap().expect("rtt");
}

#[tokio::test]
async fn keep_alive_pings_when_idle() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.keep_alive = Duration::from_millis(150);
    let (mut n, raw) = node_and_raw(cfg).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    for _ in 0..2 {
        let got = s
            .read_until(Duration::from_secs(2), |e| {
                matches!(e.body, Some(envelope::Body::Ping(_))).then_some(())
            })
            .await;
        assert!(got.is_some(), "keep-alive Ping");
    }
}

#[tokio::test]
async fn capability_update_changes_effective_caps() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    let info = n.session_up(WAIT).await;
    assert!(info.caps.pull());
    s.send_body(envelope::Body::CapUpdate(CapabilityUpdate {
        caps: vec![Capability {
            name: "clip.text".into(),
            version: 1,
            params: Default::default(),
        }],
    }))
    .await;
    let caps = n
        .expect(WAIT, |e| match e {
            TransportEvent::CapsChanged { caps, .. } => Some(caps.clone()),
            _ => None,
        })
        .await;
    assert!(caps.contains("clip.text"));
    assert!(!caps.pull());
}

/// Updates within a second of each other: the last one still counts, after the second.
#[tokio::test]
async fn the_last_of_quick_capability_updates_is_not_lost() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    for version in 1..=4 {
        s.send_body(envelope::Body::CapUpdate(CapabilityUpdate {
            caps: vec![Capability {
                name: "clip.text".into(),
                version,
                params: Default::default(),
            }],
        }))
        .await;
    }
    let mut seen = Vec::new();
    for _ in 0..2 {
        let version = n
            .expect(WAIT, |e| match e {
                TransportEvent::CapsChanged { peer_caps, .. } => Some(peer_caps[0].version),
                _ => None,
            })
            .await;
        seen.push((version, Instant::now()));
    }
    assert_eq!((seen[0].0, seen[1].0), (1, 4));
    assert!(seen[1].1 - seen[0].1 >= Duration::from_millis(900));
}

/// Our capabilities change after our Hello has gone out and before the peer's has arrived.
#[tokio::test]
async fn capabilities_changed_during_the_hello_reach_the_peer() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let conn = raw.session(&n.pk(), n.addr()).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    // The first byte of our Hello opens the stream; the node answers with its own Hello.
    let mut frame = BytesMut::new();
    hello(0).encode_frame(&mut frame).unwrap();
    send.write_all(&frame[..1]).await.unwrap();
    let (mut rd, mut pending) = (ControlReader::new(), BytesMut::new());
    let first = read_env(&mut recv, &mut rd, &mut pending).await.unwrap();
    assert!(matches!(first.body, Some(envelope::Body::Hello(_))));
    let caps = vec![Capability {
        name: "clip.text".into(),
        version: 7,
        params: Default::default(),
    }];
    n.t.set_peer(raw.id.public_key(), Some(caps.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    send.write_all(&frame[1..]).await.unwrap();
    n.session_up(WAIT).await;
    let next = timeout(WAIT, read_env(&mut recv, &mut rd, &mut pending))
        .await
        .expect("an update")
        .unwrap();
    let Some(envelope::Body::CapUpdate(u)) = next.body else {
        panic!("not an update: {next:?}");
    };
    assert_eq!(u.caps, caps);
}

#[tokio::test]
async fn ping_flood_closes_rate_limited() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    for i in 0..200 {
        s.send_body(envelope::Body::Ping(Ping { nonce: i })).await;
    }
    assert_eq!(
        close_code(&s.conn).await,
        Some(CloseCode::RateLimited.as_u64())
    );
    // At most one Pong per second was sent back.
    let mut pongs = 0;
    while let Some(e) = timeout(Duration::from_millis(100), s.read())
        .await
        .ok()
        .flatten()
    {
        if matches!(e.body, Some(envelope::Body::Pong(_))) {
            pongs += 1;
        }
    }
    assert!(pongs <= 1, "{pongs} pongs");
}

/// SR2-01: a peer that keeps offering far above our offer rate (after the engine's
/// `RATE_LIMITED` acks) is closed with `RATE_LIMITED` (07 §7.2), like a `Ping` flood.
#[tokio::test]
async fn offer_flood_closes_rate_limited() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    for _ in 0..300 {
        s.send_body(envelope::Body::ClipOffer(ClipOffer::default()))
            .await;
    }
    assert_eq!(
        close_code(&s.conn).await,
        Some(CloseCode::RateLimited.as_u64())
    );
    assert_eq!(
        session_down(&mut n).await,
        SessionEnd::LocalClosed(CloseCode::RateLimited)
    );
}

/// Offers within the honest pattern (a full burst plus the sustained rate) keep the session.
#[tokio::test]
async fn offers_within_the_limit_keep_the_session() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    for _ in 0..30 {
        s.send_body(envelope::Body::ClipOffer(ClipOffer::default()))
            .await;
    }
    s.send_body(envelope::Body::Ping(Ping { nonce: 7 })).await;
    let pong = s
        .read_until(WAIT, |e| {
            matches!(e.body, Some(envelope::Body::Pong(_))).then_some(())
        })
        .await;
    assert!(pong.is_some(), "session still up after 30 offers");
    assert!(s.conn.close_reason().is_none());
}

/// SR2-05: a flood of envelopes that have no limit of their own closes `RATE_LIMITED` once it
/// passes 5 × the sum of the per-type limits in 10 s (805 with the defaults, 07 §7.2).
#[tokio::test]
async fn envelope_floods_close_rate_limited() {
    let floods: [fn() -> envelope::Body; 3] = [
        || {
            envelope::Body::Error(Error {
                code: ErrorCode::BadRequest as i32,
                ref_msg_id: 0,
                detail: String::new(),
            })
        },
        || envelope::Body::Pong(Pong { nonce: 1 }),
        || envelope::Body::ClipAck(ClipAck::default()),
    ];
    for make in floods {
        let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
        let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
        n.session_up(WAIT).await;
        let name = format!("{:?}", make());
        for _ in 0..1_000 {
            s.send_body(make()).await;
        }
        assert_eq!(
            close_code(&s.conn).await,
            Some(CloseCode::RateLimited.as_u64()),
            "{name}"
        );
        assert_eq!(
            session_down(&mut n).await,
            SessionEnd::LocalClosed(CloseCode::RateLimited),
            "{name}"
        );
    }
}

/// Traffic at the per-type limits (10 s worth at once), plus answers to our messages, keeps the
/// session.
#[tokio::test]
async fn traffic_at_the_per_type_limits_keeps_the_session() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    let mut bodies: Vec<envelope::Body> = Vec::new();
    bodies.extend((0..30).map(|_| envelope::Body::ClipOffer(ClipOffer::default())));
    bodies.extend((0..100).map(|_| {
        envelope::Body::Error(Error {
            code: ErrorCode::BadRequest as i32,
            ref_msg_id: 0,
            detail: String::new(),
        })
    }));
    bodies.extend((0..10).map(|_| {
        envelope::Body::CapUpdate(CapabilityUpdate {
            caps: nibble_transport::default_caps(),
        })
    }));
    bodies.push(envelope::Body::DeviceInfo(DeviceInfoUpdate::default()));
    bodies.extend((0..200).map(|_| envelope::Body::ClipAck(ClipAck::default())));
    bodies.extend((0..200).map(|i| envelope::Body::Pong(Pong { nonce: i })));
    for b in bodies {
        s.send_body(b).await;
    }
    s.send_body(envelope::Body::Ping(Ping { nonce: 7 })).await;
    let pong = s
        .read_until(WAIT, |e| {
            matches!(e.body, Some(envelope::Body::Pong(_))).then_some(())
        })
        .await;
    assert!(pong.is_some(), "session still up");
    assert!(s.conn.close_reason().is_none());
    // Drain: the node saw no SessionDown.
    n.quiet(Duration::from_millis(200), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
}

#[tokio::test]
async fn sent_errors_are_rate_limited() {
    let (a, b) = session_pair().await;
    let mut limited = 0;
    for _ in 0..30 {
        let r =
            a.t.send(
                b.device(),
                envelope::Body::Error(Error {
                    code: ErrorCode::BadRequest as i32,
                    ref_msg_id: 0,
                    detail: "test".into(),
                }),
            )
            .await;
        match r {
            Ok(_) => {}
            Err(SendError::RateLimited) => limited += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert!(limited >= 19, "{limited} limited");
}

#[tokio::test]
async fn hello_and_reserved_bodies_cannot_be_sent() {
    let (a, b) = session_pair().await;
    for body in [
        hello(0).body.unwrap(),
        envelope::Body::Ping(Ping { nonce: 1 }),
    ] {
        assert_eq!(a.t.send(b.device(), body).await, Err(SendError::Reserved));
    }
    let r = a.t.send(
        Identity::generate().device_id(),
        envelope::Body::Unpair(Default::default()),
    );
    assert_eq!(r.await, Err(SendError::NoSession));
}

#[tokio::test]
async fn unpair_sends_unpair_then_closes() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    let info = n.session_up(WAIT).await;
    let t = n.t.clone();
    let unpair = tokio::spawn(async move { t.unpair(info.peer).await });
    let got = s
        .read_until(WAIT, |e| {
            matches!(e.body, Some(envelope::Body::Unpair(_))).then_some(())
        })
        .await;
    assert!(got.is_some());
    assert_eq!(
        close_code(&s.conn).await,
        Some(CloseCode::Unpaired.as_u64())
    );
    timeout(WAIT, unpair).await.unwrap().unwrap();
    assert_eq!(
        session_down(&mut n).await,
        SessionEnd::LocalClosed(CloseCode::Unpaired)
    );
}

#[tokio::test]
async fn extra_bidi_stream_is_reset() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    let (mut send, mut recv) = timeout(WAIT, s.conn.open_bi()).await.unwrap().unwrap();
    send.write_all(b"x").await.unwrap();
    let r = timeout(WAIT, recv.read(&mut [0u8; 8])).await.unwrap();
    match r {
        Err(quinn::ReadError::Reset(code)) => {
            assert_eq!(
                code.into_inner(),
                nibble_transport::StreamCode::UnknownStreamKind.as_u64()
            )
        }
        other => panic!("{other:?}"),
    }
    // The session survives.
    n.quiet(Duration::from_millis(100), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
}

#[tokio::test]
async fn shutdown_closes_with_shutting_down() {
    let (mut a, mut b) = session_pair().await;
    a.t.shutdown().await;
    assert_eq!(
        session_down(&mut b).await,
        SessionEnd::PeerClosed(CloseCode::ShuttingDown)
    );
    let _ = &mut a;
}

/// The goodbye is one datagram that QUIC does not repeat. Without it the other side would keep the
/// session until the idle timeout.
#[tokio::test]
async fn a_lost_goodbye_is_repeated() {
    let blocked = Arc::new(AtomicBool::new(false));
    // It hears nothing any more once it closes: it would answer with a stateless reset, which ends
    // the session too, and often before the goodbye comes again.
    let deaf = Arc::new(AtomicBool::new(false));
    let mut cfg = test_config(LOOPBACK4);
    let filter = deaf.clone();
    cfg.datagram_filter = Some(Arc::new(move |_| !filter.load(Ordering::Relaxed)));
    let mut a = Node::start(cfg).await;
    let mut cfg = test_config(LOOPBACK4);
    let filter = blocked.clone();
    cfg.datagram_filter = Some(Arc::new(move |_| !filter.load(Ordering::Relaxed)));
    let mut b = Node::start(cfg).await;
    link(&a, &b);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    blocked.store(true, Ordering::Relaxed);
    deaf.store(true, Ordering::Relaxed);
    tokio::join!(a.t.shutdown(), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        blocked.store(false, Ordering::Relaxed);
    });
    assert_eq!(
        session_down(&mut b).await,
        SessionEnd::PeerClosed(CloseCode::ShuttingDown)
    );
}

#[tokio::test]
async fn datagrams_are_accepted_and_dropped() {
    let (mut n, raw) = node_and_raw(test_config(LOOPBACK4)).await;
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    n.session_up(WAIT).await;
    // Negotiated (03 §3.2) but unused in v1.0: ignored, never fatal.
    let max = s.conn.max_datagram_size().expect("datagrams enabled");
    assert!(max >= 1000);
    for _ in 0..20 {
        s.conn
            .send_datagram(bytes::Bytes::from(vec![0u8; 1000]))
            .unwrap();
    }
    s.send_body(envelope::Body::Ping(Ping { nonce: 1 })).await;
    let pong = s
        .read_until(WAIT, |e| {
            matches!(e.body, Some(envelope::Body::Pong(_))).then_some(())
        })
        .await;
    assert!(pong.is_some());
    n.quiet(Duration::from_millis(100), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
}

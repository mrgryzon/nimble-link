// SPDX-License-Identifier: GPL-3.0-or-later
//! Pins, ALPN authorization and pre-auth limits (03 §3.3, §3.4, 07 §7.1, 02 §2.2).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use nibble_crypto::Identity;
use nibble_transport::{
    CloseCode, PairDialError, PinFailure, TransportConfig, TransportEvent, Via,
};
use quinn::ConnectionError;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const SHORT: Duration = Duration::from_millis(300);

fn is_bad_certificate(e: &ConnectionError) -> bool {
    match e {
        ConnectionError::ConnectionClosed(c) => u64::from(c.error_code) == 0x12a,
        ConnectionError::TransportError(t) => u64::from(t.code) == 0x12a,
        _ => false,
    }
}

async fn pin_failure(n: &mut Node) -> (Option<nibble_crypto::DeviceId>, PinFailure) {
    n.expect(WAIT, |e| match e {
        TransportEvent::PinFailure { peer, kind, .. } => Some((*peer, *kind)),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn unpaired_prober_gets_no_application_bytes() {
    for via in [Via::Udp, Via::Tcp] {
        unpaired_prober(via).await;
    }
}

async fn unpaired_prober(via: Via) {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let raw = Raw::over(via, Identity::generate());
    // The server's verifier rejects the unknown key: TLS alert bad_certificate (0x12a). A
    // TLS 1.3 client may finish its side first and see the close right after (ADR 0002).
    match raw.session(&a.pk(), a.addr()).await {
        Err(e) => assert!(is_bad_certificate(&e), "{e:?}"),
        Ok(conn) => {
            let e = timeout(WAIT, conn.closed()).await.expect("closed");
            assert!(is_bad_certificate(&e), "{e:?}");
            let st = conn.stats();
            assert_eq!(st.frame_rx.stream, 0);
            assert_eq!(st.frame_rx.datagram, 0);
        }
    }
    let (peer, kind) = pin_failure(&mut a).await;
    assert_eq!((peer, kind), (None, PinFailure::UnknownClient));
    a.quiet(SHORT, |e| matches!(e, TransportEvent::SessionUp(_)))
        .await;
}

#[tokio::test]
async fn unpinned_session_client_during_window_is_closed_before_any_stream() {
    for via in [Via::Udp, Via::Tcp] {
        unpinned_session_client_during_window(via).await;
    }
}

async fn unpinned_session_client_during_window(via: Via) {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let _window = a.t.open_pairing_window().await;
    let raw = Raw::over(via, Identity::generate());
    // The window config accepts any client key in TLS; authorization closes it right after.
    let conn = raw.session(&a.pk(), a.addr()).await.expect("handshake");
    let accept = timeout(WAIT, conn.accept_bi())
        .await
        .expect("closed in time");
    assert!(accept.is_err());
    assert_eq!(
        close_code(&conn).await,
        Some(CloseCode::ProtocolViolation.as_u64())
    );
    let st = conn.stats();
    assert_eq!(st.frame_rx.stream, 0, "no Hello or other stream data");
    assert_eq!(st.frame_rx.datagram, 0);
    assert!(a.t.stats().unauthorized >= 1);
}

#[tokio::test]
async fn pinned_session_client_works_during_window() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let _window = a.t.open_pairing_window().await;
    let raw_id = Identity::generate();
    a.pins.insert(raw_id.public_key());
    a.t.set_peer(raw_id.public_key(), None);
    let raw = Raw::new(raw_id);
    let s = RawSession::open(&raw, &a.pk(), a.addr()).await;
    let info = a.session_up(WAIT).await;
    assert!(!info.we_dialed);
    assert_eq!(info.peer_key, raw.id.public_key());
    s.conn.close(0u32.into(), b"");
}

#[tokio::test]
async fn pinned_client_is_rejected_after_revocation() {
    let (mut a, mut b) = session_pair().await;
    // Unpair on `a`'s side only: pin removed first, then the peer.
    a.pins.remove(&b.pk());
    a.t.remove_peer(b.device(), CloseCode::Unpaired);
    // `b` gets the `Unpair` message, then the control stream ends or `UNPAIRED` arrives.
    let mut got_unpair = false;
    let down = b
        .expect(WAIT, |e| match e {
            TransportEvent::Message {
                body: nibble_proto::v1::envelope::Body::Unpair(_),
                ..
            } => {
                got_unpair = true;
                None
            }
            TransportEvent::SessionDown { reason, .. } => Some(*reason),
            _ => None,
        })
        .await;
    assert!(got_unpair);
    assert!(
        matches!(
            down,
            nibble_transport::SessionEnd::PeerClosed(CloseCode::Unpaired)
                | nibble_transport::SessionEnd::ControlStreamEnded
        ),
        "{down:?}"
    );
    // `b` still trusts `a` and comes back; the next handshake fails at `a`'s verifier.
    b.t.skip_grace_once(a.device());
    b.t.set_addresses(a.device(), vec![a.addr()], false);
    let (peer, kind) = pin_failure(&mut b).await;
    assert_eq!(peer, Some(a.device()));
    assert_eq!(kind, PinFailure::RejectedByPeer);
    let (_, kind) = pin_failure(&mut a).await;
    assert_eq!(kind, PinFailure::UnknownClient);
    a.quiet(SHORT, |e| matches!(e, TransportEvent::SessionUp(_)))
        .await;
}

#[tokio::test]
async fn wrong_server_key_is_a_pin_failure() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(test_config(LOOPBACK4)).await;
    for cfg in [test_config(LOOPBACK4), without_udp(test_config(LOOPBACK4))] {
        wrong_server_key(&mut a, &b, cfg).await;
    }
}

async fn wrong_server_key(a: &mut Node, b: &Node, answers: TransportConfig) {
    let c = Node::start(answers).await;
    a.trust(b);
    // `b`'s address now answers with `c`'s key.
    a.t.skip_grace_once(b.device());
    a.t.set_addresses(b.device(), vec![c.addr()], false);
    let (peer, kind) = pin_failure(a).await;
    assert_eq!((peer, kind), (Some(b.device()), PinFailure::WrongServerKey));
}

#[tokio::test]
async fn non_local_sources_are_dropped_silently() {
    let mut cfg = test_config(LOOPBACK4);
    // Treat 127.0.0.1 as if it were outside the local scope.
    cfg.datagram_filter = Some(Arc::new(|src| !src.ip().is_loopback()));
    let a = Node::start(cfg).await;
    let raw = Raw::new(Identity::generate());
    let r = timeout(Duration::from_millis(800), raw.session(&a.pk(), a.addr())).await;
    assert!(r.is_err(), "no answer at all: {r:?}");
    assert!(a.t.stats().dropped_datagrams > 0);
    assert_eq!(a.t.stats().inbound_inflight, 0);
}

#[tokio::test]
async fn non_local_addresses_are_never_dialed() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(test_config(LOOPBACK4)).await;
    a.trust(&b);
    a.t.skip_grace_once(b.device());
    a.t.set_addresses(b.device(), vec!["8.8.8.8:4433".parse().unwrap()], false);
    a.quiet(SHORT, |e| {
        matches!(
            e,
            TransportEvent::PinFailure { .. } | TransportEvent::SessionUp(_)
        )
    })
    .await;
    assert!(a.t.sessions().await.is_empty());
}

#[tokio::test]
async fn stalled_handshake_is_abandoned_at_the_deadline() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_millis(400);
    let a = Node::start(cfg).await;
    let raw = Raw::stalled(Identity::generate());
    let conn = raw
        .ep
        .connect_with(quinn_client(&raw, &a), a.addr(), "nibble.invalid")
        .unwrap();
    let wait = async {
        loop {
            if a.t.stats().handshake_timeouts >= 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(Duration::from_secs(3), wait)
        .await
        .expect("deadline hit");
    drop(conn);
}

/// SR2: the dial side has its own handshake deadline (07 §7.3), so a
/// silent or stalling responder cannot hold a dial for the 300 s idle timeout.
#[tokio::test]
async fn dial_side_handshake_deadline() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_millis(400);
    let a = Node::start(cfg).await;
    // A UDP socket that receives the Initial and never answers.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    let started = std::time::Instant::now();
    let r = timeout(
        Duration::from_secs(3),
        a.t.dial_pairing(Identity::generate().public_key(), &[addr]),
    )
    .await
    .expect("the dial gives up at the handshake deadline, not at the idle timeout");
    assert!(matches!(r, Err(PairDialError::Failed)), "{r:?}");
    assert!(started.elapsed() >= Duration::from_millis(400));
    let mut buf = [0u8; 1500];
    silent.set_nonblocking(true).unwrap();
    assert!(silent.recv_from(&mut buf).is_ok(), "an Initial was sent");
}

fn quinn_client(raw: &Raw, server: &Node) -> quinn::ClientConfig {
    let tls = nibble_crypto::session_client_config(&raw.id, &server.pk()).unwrap();
    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls)).unwrap();
    quinn::ClientConfig::new(Arc::new(quic))
}

#[tokio::test]
async fn per_source_in_flight_limit() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_secs(2);
    let a = Node::start(cfg).await;
    let raws: Vec<Raw> = (0..3).map(|_| Raw::stalled(Identity::generate())).collect();
    let _conns: Vec<_> = raws
        .iter()
        .map(|r| {
            r.ep.connect_with(quinn_client(r, &a), a.addr(), "nibble.invalid")
                .unwrap()
        })
        .collect();
    let wait = async {
        loop {
            let s = a.t.stats();
            assert!(s.inbound_inflight <= 2, "{s:?}");
            if s.dropped_attempts >= 1 && s.inbound_inflight == 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(2), wait)
        .await
        .expect("third dropped");
}

#[tokio::test]
async fn retry_under_load_from_other_sources() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_secs(2);
    let mut a = Node::start(cfg).await;
    let stalled: Vec<Raw> = ["127.0.0.2", "127.0.0.3"]
        .iter()
        .map(|ip| Raw::bound_at(ip, Identity::generate(), Arc::new(|_, _| false)))
        .collect();
    let _c: Vec<_> = stalled
        .iter()
        .map(|r| {
            r.ep.connect_with(quinn_client(r, &a), a.addr(), "nibble.invalid")
                .unwrap()
        })
        .collect();
    let wait = async {
        while a.t.stats().inbound_inflight < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(2), wait)
        .await
        .expect("two in flight");
    // A third, live source must prove its address first; then it completes its handshake.
    let id = Identity::generate();
    a.pins.insert(id.public_key());
    a.t.set_peer(id.public_key(), None);
    let raw = Raw::bound_at("127.0.0.4", id, Arc::new(|_, _| true));
    let s = RawSession::open(&raw, &a.pk(), a.addr()).await;
    assert!(a.t.stats().retries >= 1);
    a.session_up(WAIT).await;
    drop(s);
}

#[tokio::test]
async fn pre_auth_stream_limits_until_both_hellos() {
    for via in [Via::Udp, Via::Tcp] {
        pre_auth_stream_limits(via).await;
    }
}

async fn pre_auth_stream_limits(via: Via) {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    a.pins.insert(id.public_key());
    a.t.set_peer(id.public_key(), None);
    let raw = Raw::over(via, id);
    let conn = raw.session(&a.pk(), a.addr()).await.expect("connect");
    let (mut send, recv) = conn.open_bi().await.unwrap();
    // Before the Hellos: one bidirectional stream (the control stream), no unidirectional.
    assert!(timeout(SHORT, conn.open_bi()).await.is_err());
    assert!(timeout(SHORT, conn.open_uni()).await.is_err());
    write_env(&mut send, &hello(0)).await;
    let mut s = RawSession {
        conn: conn.clone(),
        send,
        recv,
        rd: nibble_proto::ControlReader::new(),
        pending: bytes::BytesMut::new(),
        next_id: 2,
    };
    assert!(matches!(
        s.read().await.and_then(|e| e.body),
        Some(nibble_proto::v1::envelope::Body::Hello(_))
    ));
    // Raised after both Hellos.
    timeout(WAIT, conn.open_uni())
        .await
        .expect("uni credit")
        .unwrap();
}

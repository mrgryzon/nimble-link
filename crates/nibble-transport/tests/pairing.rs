// SPDX-License-Identifier: GPL-3.0-or-later
//! `nibble-pair/1` plumbing (02 §2.2–2.4, 03 §3.3, §3.6).

mod common;

use std::time::Duration;

use bytes::BytesMut;
use common::*;
use nibble_crypto::Identity;
use nibble_proto::v1::{PairComplete, PairEnvelope, PairRequest, pair_envelope};
use nibble_transport::{CloseCode, PairClose, PairDialError, PairIoError, PairRole};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

fn request() -> PairEnvelope {
    PairEnvelope {
        body: Some(pair_envelope::Body::Req(PairRequest {
            v: 1,
            mac: vec![1; 32],
            name: "initiator".into(),
            kind: 3,
            disc_key: vec![2; 32],
            ..Default::default()
        })),
    }
}

#[tokio::test]
async fn window_hands_over_authenticated_pairing_connections() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(test_config(LOOPBACK4)).await;
    let mut window = b.t.open_pairing_window().await;
    // Neither side pins the other: pairing does not need pins.
    let dial = {
        let t = a.t.clone();
        let (pk, addr) = (b.pk(), b.addr());
        tokio::spawn(async move { t.dial_pairing(pk, &[addr]).await })
    };
    let mut r = timeout(WAIT, window.accept()).await.unwrap().expect("conn");
    let mut i = dial.await.unwrap().expect("dialed");
    assert_eq!(i.role(), PairRole::Initiator);
    assert_eq!(r.role(), PairRole::Responder);
    assert_eq!(*i.peer_key(), b.pk());
    assert_eq!(*r.peer_key(), a.pk());
    assert_eq!(r.remote_address(), a.addr());
    // Both sides derive the same exporter value E.
    assert!(i.channel_binding() == r.channel_binding());
    // R cannot speak first; I opens the stream with its first message.
    assert_eq!(
        r.send(&PairEnvelope::default()).await,
        Err(PairIoError::NoStream)
    );
    i.send(&request()).await.unwrap();
    let got = timeout(WAIT, r.recv()).await.unwrap().unwrap();
    assert_eq!(got, request());
    let done = PairEnvelope {
        body: Some(pair_envelope::Body::Done(PairComplete::default())),
    };
    r.send(&done).await.unwrap();
    assert_eq!(timeout(WAIT, i.recv()).await.unwrap().unwrap(), done);
    r.close(PairClose::Paired);
    assert_eq!(
        timeout(WAIT, i.closed()).await.unwrap(),
        Some(CloseCode::Paired)
    );
}

#[tokio::test]
async fn pairing_dial_without_window_fails() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(test_config(LOOPBACK4)).await;
    let r = a.t.dial_pairing(b.pk(), &[b.addr()]).await;
    assert!(matches!(r, Err(PairDialError::Failed)), "{r:?}");
    // A closed window stops offering the ALPN again.
    let w = b.t.open_pairing_window().await;
    drop(w);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let r = a.t.dial_pairing(b.pk(), &[b.addr()]).await;
    assert!(matches!(r, Err(PairDialError::Failed)), "{r:?}");
}

#[tokio::test]
async fn pairing_dial_checks_the_responder_key() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(test_config(LOOPBACK4)).await;
    let _w = b.t.open_pairing_window().await;
    let other = Identity::generate().public_key();
    let r = a.t.dial_pairing(other, &[b.addr()]).await;
    assert!(matches!(r, Err(PairDialError::WrongKey)), "{r:?}");
    let r =
        a.t.dial_pairing(b.pk(), &["8.8.8.8:5000".parse().unwrap()])
            .await;
    assert!(matches!(r, Err(PairDialError::NoLocalAddress)), "{r:?}");
}

#[tokio::test]
async fn at_most_two_pairing_connections() {
    let b = Node::start(test_config(LOOPBACK4)).await;
    let mut window = b.t.open_pairing_window().await;
    let raws: Vec<Raw> = (0..3).map(|_| Raw::new(Identity::generate())).collect();
    let c1 = raws[0].pairing(&b.pk(), b.addr()).await.unwrap();
    let _r1 = timeout(WAIT, window.accept()).await.unwrap().unwrap();
    let c2 = raws[1].pairing(&b.pk(), b.addr()).await.unwrap();
    let _r2 = timeout(WAIT, window.accept()).await.unwrap().unwrap();
    let c3 = raws[2].pairing(&b.pk(), b.addr()).await.unwrap();
    assert_eq!(
        close_code(&c3).await,
        Some(CloseCode::PairingFailed.as_u64())
    );
    assert_eq!(c3.stats().frame_rx.stream, 0);
    assert!(b.t.stats().pairing_refused >= 1);
    // The first two are untouched.
    assert!(c1.close_reason().is_none() && c2.close_reason().is_none());
}

#[tokio::test]
async fn pairing_connection_limits_stay_small() {
    let b = Node::start(test_config(LOOPBACK4)).await;
    let mut window = b.t.open_pairing_window().await;
    let raw = Raw::new(Identity::generate());
    let c = raw.pairing(&b.pk(), b.addr()).await.unwrap();
    let mut r = timeout(WAIT, window.accept()).await.unwrap().unwrap();
    let (mut send, _recv) = c.open_bi().await.unwrap();
    let mut buf = BytesMut::new();
    nibble_proto::message::WireMessage::encode_frame(&request(), &mut buf).unwrap();
    send.write_all(&buf).await.unwrap();
    timeout(WAIT, r.recv()).await.unwrap().unwrap();
    // No second bidirectional and no unidirectional stream on a pairing connection.
    assert!(
        timeout(Duration::from_millis(300), c.open_bi())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(300), c.open_uni())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn oversized_pairing_frame_fails_pairing() {
    let b = Node::start(test_config(LOOPBACK4)).await;
    let mut window = b.t.open_pairing_window().await;
    let raw = Raw::new(Identity::generate());
    let c = raw.pairing(&b.pk(), b.addr()).await.unwrap();
    let mut r = timeout(WAIT, window.accept()).await.unwrap().unwrap();
    let (mut send, _recv) = c.open_bi().await.unwrap();
    let mut buf = BytesMut::new();
    nibble_proto::frame::encode_varint(4097, &mut buf);
    send.write_all(&buf).await.unwrap();
    assert_eq!(
        timeout(WAIT, r.recv()).await.unwrap(),
        Err(PairIoError::Malformed)
    );
    assert_eq!(
        close_code(&c).await,
        Some(CloseCode::PairingFailed.as_u64())
    );
}

#[tokio::test]
async fn sessions_keep_working_while_a_window_is_open() {
    let (mut a, mut b) = session_pair().await;
    let _w = b.t.open_pairing_window().await;
    a.t.close_session(b.device(), CloseCode::NoError);
    // Reconnects through the window's server config (both ALPNs offered).
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
}

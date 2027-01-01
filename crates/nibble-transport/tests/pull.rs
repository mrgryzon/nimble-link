// SPDX-License-Identifier: GPL-3.0-or-later
//! `CLIP_PAYLOAD` pull streams (03 §3.6, §3.7, 04 §4.4, SR1-20).

mod common;

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use common::*;
use nibble_crypto::Identity;
use nibble_crypto::content::{MIME_TEXT_PLAIN_UTF8, content_hash};
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{
    ClipItemId, ClipRequest, Error, ErrorCode, StreamHeader, StreamKind, envelope,
};
use nibble_transport::{
    PullError, PullExpect, PullFailure, PullResult, ServeError, StreamCode, TransportEvent, Via,
};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

fn text(len: usize) -> Vec<u8> {
    (0..len).map(|i| b'a' + (i % 26) as u8).collect()
}

fn item(counter: u64) -> ClipItemId {
    ClipItemId {
        origin: vec![7; 16],
        counter,
    }
}

fn request(transfer_id: u64, counter: u64) -> ClipRequest {
    ClipRequest {
        id: Some(item(counter)),
        mime: MIME_TEXT_PLAIN_UTF8.into(),
        transfer_id,
        offset: 0,
    }
}

fn expect_for(data: &[u8]) -> PullExpect {
    PullExpect {
        mime: MIME_TEXT_PLAIN_UTF8.into(),
        size: data.len() as u64,
        hash: content_hash(MIME_TEXT_PLAIN_UTF8, data).unwrap(),
    }
}

async fn next_request(n: &mut Node) -> ClipRequest {
    n.expect(WAIT, |e| match e {
        TransportEvent::Message {
            body: envelope::Body::ClipRequest(r),
            ..
        } => Some(r.clone()),
        _ => None,
    })
    .await
}

async fn pull_result(n: &mut Node) -> (u64, PullResult) {
    n.expect(WAIT, |e| match e {
        TransportEvent::PullFinished {
            transfer_id,
            result,
            ..
        } => Some((*transfer_id, result.clone())),
        _ => None,
    })
    .await
}

/// `a` pulls `served` from `b` while expecting `expected`.
async fn pull_between(
    a: &mut Node,
    b: &mut Node,
    tid: u64,
    expected: &[u8],
    served: Vec<u8>,
) -> PullResult {
    a.t.pull(b.device(), request(tid, 1), expect_for(expected))
        .await
        .unwrap();
    let r = next_request(b).await;
    assert_eq!(r.transfer_id, tid);
    b.t.serve_pull(a.device(), tid, Bytes::from(served))
        .await
        .unwrap();
    let (t, res) = pull_result(a).await;
    assert_eq!(t, tid);
    res
}

#[tokio::test]
async fn pulls_of_several_sizes() {
    let (mut a, mut b) = session_pair().await;
    for (tid, len) in [(1, 16 << 10), (2, 64 << 10), (3, 1 << 20)] {
        let data = text(len);
        let res = pull_between(&mut a, &mut b, tid, &data, data.clone()).await;
        assert!(res == PullResult::Ok(data), "size {len}: {res:?}");
    }
}

/// The largest image synced by default.
#[tokio::test]
async fn a_pull_of_20_mib() {
    for via in [Via::Udp, Via::Tcp] {
        let (mut a, mut b) = session_pair_over(via).await;
        let data = text(20 << 20);
        let res = pull_between(&mut a, &mut b, 1, &data, data.clone()).await;
        assert!(res == PullResult::Ok(data), "{via}");
    }
}

/// Measurements, one process each for the memory: `cargo test --release -p nibble-transport --test pull
/// -- --ignored --nocapture measure_udp`, then `measure_tcp`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn measure_udp() {
    measure(Via::Udp).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn measure_tcp() {
    measure(Via::Tcp).await;
}

/// The most memory this process has used, in MiB.
fn peak() -> usize {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let kb = s.lines().find_map(|l| l.strip_prefix("VmHWM:")).unwrap();
    kb.trim()
        .split(' ')
        .next()
        .unwrap()
        .parse::<usize>()
        .unwrap()
        / 1024
}

/// Prints how long a handshake, the first 1 MiB of a session and 20 MiB take, how long a control
/// message takes during the latter, and the memory of both sides with the data.
#[allow(clippy::print_stdout)]
async fn measure(via: Via) {
    let median = |mut t: Vec<Duration>| {
        t.sort();
        t[t.len() / 2]
    };
    let n = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    n.pins.insert(id.public_key());
    let raw = Raw::over(via, id);
    let mut handshakes = Vec::new();
    for _ in 0..5 {
        let start = std::time::Instant::now();
        raw.session(&n.pk(), n.addr()).await.unwrap();
        handshakes.push(start.elapsed());
        // The listener needs a moment to free the place of this source.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let data = text(1 << 20);
    let mut first = Vec::new();
    for _ in 0..7 {
        let (mut a, mut b) = session_pair_over(via).await;
        let start = std::time::Instant::now();
        pull_between(&mut a, &mut b, 1, &data, data.clone()).await;
        first.push(start.elapsed());
    }
    println!(
        "{via}: handshake median {:?}, first 1 MiB median {:?}",
        median(handshakes),
        median(first)
    );
    let (mut a, mut b) = session_pair_over(via).await;
    let data = text(20 << 20);
    let (mut times, mut rtts) = (Vec::new(), Vec::new());
    for tid in 1..=9 {
        // More than one ping a second is refused.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let start = std::time::Instant::now();
        a.t.pull(b.device(), request(tid, tid), expect_for(&data))
            .await
            .unwrap();
        next_request(&mut b).await;
        b.t.serve_pull(a.device(), tid, Bytes::from(data.clone()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        rtts.push(b.t.ping(a.device(), WAIT).await.unwrap());
        assert!(matches!(pull_result(&mut a).await.1, PullResult::Ok(_)));
        times.push(start.elapsed());
    }
    times.sort();
    rtts.sort();
    println!(
        "{via}: 20 MiB median {:?} (best {:?}, worst {:?}); ping meanwhile median {:?}, max {:?}; at most {} MiB in memory",
        times[4],
        times[0],
        times[8],
        rtts[4],
        rtts[8],
        peak()
    );
}

/// A session over TCP through a relay: `b` pulls from `a`.
async fn relayed(rate: u64) -> (Node, Node, Relay) {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let mut b = Node::start(test_config(LOOPBACK4)).await;
    let relay = Relay::start(a.addr(), rate).await;
    a.trust(&b);
    b.trust(&a);
    b.t.skip_grace_once(a.device());
    b.t.set_addresses(a.device(), vec![relay.addr], false);
    assert_eq!(b.session_up(WAIT).await.via, Via::Tcp);
    a.session_up(WAIT).await;
    (a, b, relay)
}

/// Memory of this process in MiB.
fn rss() -> usize {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap();
    s.split(' ').nth(1).unwrap().parse::<usize>().unwrap() / 256
}

/// A small message does not wait for a large transfer on a slow network: only the queue of the link
/// and the kernel's buffer are in front of it.
#[tokio::test]
#[allow(clippy::print_stdout)]
async fn text_passes_a_large_transfer_on_a_slow_link() {
    let (mut a, mut b, _relay) = relayed(4 << 20).await;
    let data = text(8 << 20);
    b.t.pull(a.device(), request(1, 1), expect_for(&data))
        .await
        .unwrap();
    next_request(&mut a).await;
    a.t.serve_pull(b.device(), 1, Bytes::from(data.clone()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let rtt = a.t.ping(b.device(), WAIT).await.unwrap();
    println!("ping during a transfer at 4 MiB/s: {rtt:?}");
    assert!(rtt < Duration::from_millis(900), "{rtt:?}");
    let (_, res) = pull_result(&mut b).await;
    assert!(res == PullResult::Ok(data));
}

/// The peer stops reading in the middle of a large transfer: it costs a bounded amount of memory, and
/// other peers, over UDP and over TCP, notice nothing.
#[tokio::test]
#[allow(clippy::print_stdout)]
async fn a_stalled_tcp_peer_holds_up_nobody() {
    let (mut a, mut b, relay) = relayed(4 << 20).await;
    let others = [Via::Udp, Via::Tcp].map(|via| {
        let id = Identity::generate();
        a.pins.insert(id.public_key());
        a.t.set_peer(id.public_key(), None);
        Raw::over(via, id)
    });
    let data = Bytes::from(text(20 << 20));
    b.t.pull(a.device(), request(1, 1), expect_for(&data))
        .await
        .unwrap();
    next_request(&mut a).await;
    let before = rss();
    a.t.serve_pull(b.device(), 1, data).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    relay.rate.store(0, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(700)).await;
    for raw in &others {
        let start = std::time::Instant::now();
        let mut s = RawSession::open(raw, &a.pk(), a.addr()).await;
        s.send_body(envelope::Body::Ping(nibble_proto::v1::Ping { nonce: 1 }))
            .await;
        s.read_until(WAIT, |e| {
            matches!(e.body, Some(envelope::Body::Pong(_))).then_some(())
        })
        .await
        .expect("pong");
        assert!(start.elapsed() < Duration::from_millis(500));
    }
    let grown = rss().saturating_sub(before);
    println!("memory during the stall: +{grown} MiB");
    assert!(grown < 12, "+{grown} MiB");
    // It goes on where it stopped.
    relay
        .rate
        .store(1 << 30, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(pull_result(&mut b).await.1, PullResult::Ok(_)));
}

#[tokio::test]
async fn corrupted_payload_is_invalid() {
    let (mut a, mut b) = session_pair().await;
    let data = text(64 << 10);
    let mut bad = data.clone();
    bad[1000] ^= 1;
    let res = pull_between(&mut a, &mut b, 1, &data, bad).await;
    assert_eq!(res, PullResult::Invalid);
}

#[tokio::test]
async fn not_available_error_fails_the_pull() {
    let (mut a, mut b) = session_pair().await;
    let data = text(100);
    a.t.pull(b.device(), request(5, 1), expect_for(&data))
        .await
        .unwrap();
    let r_msg = b
        .expect(WAIT, |e| match e {
            TransportEvent::Message {
                msg_id,
                body: envelope::Body::ClipRequest(_),
                ..
            } => Some(*msg_id),
            _ => None,
        })
        .await;
    b.t.send(
        a.device(),
        envelope::Body::Error(Error {
            code: ErrorCode::NotAvailable as i32,
            ref_msg_id: r_msg,
            detail: String::new(),
        }),
    )
    .await
    .unwrap();
    let (tid, res) = pull_result(&mut a).await;
    assert_eq!(tid, 5);
    assert_eq!(
        res,
        PullResult::Unavailable(PullFailure::PeerError(ErrorCode::NotAvailable as i32))
    );
    // The Error ended the request on the origin: serving it now is refused.
    assert_eq!(
        b.t.serve_pull(a.device(), 5, Bytes::from(data)).await,
        Err(ServeError::UnknownRequest)
    );
}

#[tokio::test]
async fn requester_limits() {
    let (mut a, b) = session_pair().await;
    let data = text(10);
    for tid in 1..=4 {
        a.t.pull(b.device(), request(tid, 1), expect_for(&data))
            .await
            .unwrap();
    }
    assert_eq!(
        a.t.pull(b.device(), request(5, 1), expect_for(&data)).await,
        Err(PullError::TooMany)
    );
    a.t.cancel_pull(b.device(), 4);
    assert_eq!(
        a.t.pull(b.device(), request(3, 1), expect_for(&data)).await,
        Err(PullError::TransferId)
    );
    a.t.pull(b.device(), request(6, 1), expect_for(&data))
        .await
        .unwrap();
    let _ = &mut a;
}

#[tokio::test]
async fn each_item_is_served_at_most_three_times() {
    let (mut a, mut b) = session_pair().await;
    let data = text(1000);
    for tid in 1..=3 {
        let res = pull_between(&mut a, &mut b, tid, &data, data.clone()).await;
        assert!(res == PullResult::Ok(data.clone()));
    }
    a.t.pull(b.device(), request(4, 1), expect_for(&data))
        .await
        .unwrap();
    next_request(&mut b).await;
    assert_eq!(
        b.t.serve_pull(a.device(), 4, Bytes::from(data.clone()))
            .await,
        Err(ServeError::Refused)
    );
    let (_, res) = pull_result(&mut a).await;
    assert_eq!(
        res,
        PullResult::Unavailable(PullFailure::PeerError(ErrorCode::NotAvailable as i32))
    );
    // Another item is served normally.
    a.t.pull(b.device(), request(5, 2), expect_for(&data))
        .await
        .unwrap();
    next_request(&mut b).await;
    b.t.serve_pull(a.device(), 5, Bytes::from(data.clone()))
        .await
        .unwrap();
    assert!(pull_result(&mut a).await.1 == PullResult::Ok(data));
}

/// A node `n` and a raw peer that is the origin of the items `n` pulls.
async fn raw_origin() -> (Node, RawSession, nibble_crypto::DeviceId, Raw) {
    let mut n = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    n.pins.insert(id.public_key());
    n.t.set_peer(id.public_key(), None);
    let raw = Raw::new(id);
    let s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    let info = n.session_up(WAIT).await;
    (n, s, info.peer, raw)
}

async fn raw_reads_request(s: &mut RawSession) -> (u64, ClipRequest) {
    s.read_until(WAIT, |e| match &e.body {
        Some(envelope::Body::ClipRequest(r)) => Some((e.msg_id, r.clone())),
        _ => None,
    })
    .await
    .expect("request")
}

async fn raw_payload(
    s: &RawSession,
    kind: StreamKind,
    tid: u64,
    size: u64,
    data: &[u8],
) -> quinn::SendStream {
    let mut send = s.conn.open_uni().await.unwrap();
    let mut buf = BytesMut::new();
    StreamHeader {
        kind: kind as i32,
        transfer_id: tid,
        size,
    }
    .encode_frame(&mut buf)
    .unwrap();
    send.write_all(&buf).await.unwrap();
    send.write_all(data).await.unwrap();
    send
}

#[tokio::test]
async fn size_mismatch_and_extra_bytes() {
    let (mut n, mut s, peer, _raw) = raw_origin().await;
    let data = text(100);
    // Announced size differs from the offer.
    n.t.pull(peer, request(1, 1), expect_for(&data))
        .await
        .unwrap();
    raw_reads_request(&mut s).await;
    let mut send = raw_payload(&s, StreamKind::ClipPayload, 1, 99, &data[..99]).await;
    let _ = send.finish();
    assert_eq!(
        pull_result(&mut n).await,
        (1, PullResult::Unavailable(PullFailure::SizeMismatch))
    );
    // More bytes than announced.
    n.t.pull(peer, request(2, 1), expect_for(&data))
        .await
        .unwrap();
    raw_reads_request(&mut s).await;
    let mut extra = data.clone();
    extra.extend_from_slice(b"zz");
    let mut send = raw_payload(&s, StreamKind::ClipPayload, 2, 100, &extra).await;
    let _ = send.finish();
    assert_eq!(
        pull_result(&mut n).await,
        (2, PullResult::Unavailable(PullFailure::TooLong))
    );
    // Fewer bytes than announced.
    n.t.pull(peer, request(3, 1), expect_for(&data))
        .await
        .unwrap();
    raw_reads_request(&mut s).await;
    let mut send = raw_payload(&s, StreamKind::ClipPayload, 3, 100, &data[..50]).await;
    let _ = send.finish();
    assert_eq!(
        pull_result(&mut n).await,
        (3, PullResult::Unavailable(PullFailure::Short))
    );
}

#[tokio::test]
async fn unknown_kind_and_unknown_transfer() {
    let (mut n, s, _peer, _raw) = raw_origin().await;
    let send = raw_payload(&s, StreamKind::File, 1, 3, b"abc").await;
    let code = timeout(WAIT, send.stopped()).await.unwrap();
    assert_eq!(
        code.unwrap().map(|c| c.into_inner()),
        Some(StreamCode::UnknownStreamKind.as_u64())
    );
    let send = raw_payload(&s, StreamKind::ClipPayload, 77, 3, b"abc").await;
    let code = timeout(WAIT, send.stopped()).await.unwrap();
    assert_eq!(
        code.unwrap().map(|c| c.into_inner()),
        Some(StreamCode::Cancelled.as_u64())
    );
    // The session survives both.
    n.quiet(Duration::from_millis(100), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
}

#[tokio::test]
async fn header_timeout_and_payload_stall() {
    let (mut n, mut s, peer, _raw) = raw_origin().await;
    // A uni stream that never sends its header is stopped after the header timeout (1 s).
    let mut send = s.conn.open_uni().await.unwrap();
    send.write_all(&[]).await.unwrap();
    send.write_all(&[0x05]).await.unwrap(); // partial: a length prefix only
    let code = timeout(WAIT, send.stopped()).await.unwrap();
    assert_eq!(
        code.unwrap().map(|c| c.into_inner()),
        Some(StreamCode::Cancelled.as_u64())
    );
    // A payload that stalls fails after the stall timeout (2 s).
    let data = text(100);
    n.t.pull(peer, request(1, 1), expect_for(&data))
        .await
        .unwrap();
    raw_reads_request(&mut s).await;
    let _send = raw_payload(&s, StreamKind::ClipPayload, 1, 100, &data[..10]).await;
    let res = n
        .expect(Duration::from_secs(6), |e| match e {
            TransportEvent::PullFinished { result, .. } => Some(result.clone()),
            _ => None,
        })
        .await;
    assert_eq!(res, PullResult::Unavailable(PullFailure::Stalled));
}

#[tokio::test]
async fn origin_rejects_bad_request_order() {
    let (mut n, mut s, peer, _raw) = raw_origin().await;
    // The node is the origin here: the raw peer requests.
    let id5 = s
        .send_body(envelope::Body::ClipRequest(request(5, 1)))
        .await;
    let r = next_request(&mut n).await;
    assert_eq!(r.transfer_id, 5);
    let id_bad = s
        .send_body(envelope::Body::ClipRequest(request(5, 1)))
        .await;
    let e = s
        .read_until(WAIT, |e| match &e.body {
            Some(envelope::Body::Error(err)) => Some(err.clone()),
            _ => None,
        })
        .await
        .unwrap();
    assert_eq!(e.code, ErrorCode::BadRequest as i32);
    assert_eq!(e.ref_msg_id, id_bad);
    assert_ne!(id5, id_bad);
    // Serving the valid one works; the payload arrives on a uni stream.
    let data = text(20);
    n.t.serve_pull(peer, 5, Bytes::from(data.clone()))
        .await
        .unwrap();
    let mut recv = timeout(WAIT, s.conn.accept_uni()).await.unwrap().unwrap();
    let all = timeout(WAIT, recv.read_to_end(1 << 16))
        .await
        .unwrap()
        .unwrap();
    let mut rd = nibble_proto::StreamHeaderReader::new();
    let mut buf = BytesMut::from(&all[..]);
    let h = rd.read_buf(&mut buf).unwrap().expect("header");
    assert_eq!(h.kind, StreamKind::ClipPayload as i32);
    assert_eq!((h.transfer_id, h.size), (5, 20));
    assert_eq!(&buf[..], &data[..]);
}

/// The raw peer asks for `counter` and does not read; the node serves `len` bytes.
async fn serve_unread(
    n: &mut Node,
    s: &mut RawSession,
    peer: nibble_crypto::DeviceId,
    tid: u64,
    counter: u64,
    len: usize,
) -> quinn::RecvStream {
    s.send_body(envelope::Body::ClipRequest(request(tid, counter)))
        .await;
    next_request(n).await;
    n.t.serve_pull(peer, tid, Bytes::from(text(len)))
        .await
        .unwrap();
    timeout(WAIT, s.conn.accept_uni()).await.unwrap().unwrap()
}

/// What a peer can make us queue for it: one large payload, the newest.
#[tokio::test]
async fn a_newer_large_serve_ends_the_older_one() {
    let (mut n, mut s, peer, _raw) = raw_origin().await;
    let len = 20 << 20;
    let mut first = serve_unread(&mut n, &mut s, peer, 1, 1, len).await;
    let mut second = serve_unread(&mut n, &mut s, peer, 2, 2, len).await;
    let old = timeout(WAIT, first.read_to_end(len + 64)).await.unwrap();
    assert!(old.is_err(), "the older serve must be reset");
    let new = timeout(WAIT, second.read_to_end(len + 64))
        .await
        .unwrap()
        .unwrap();
    assert!(new.ends_with(&text(len)));
}

#[tokio::test]
async fn a_large_serve_that_is_not_read_is_reset_after_the_stall_timeout() {
    let (mut n, mut s, peer, _raw) = raw_origin().await;
    let len = 20 << 20;
    let mut recv = serve_unread(&mut n, &mut s, peer, 1, 1, len).await;
    // The stall timeout of the test configuration is 2 s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let res = timeout(WAIT, recv.read_to_end(len + 64)).await.unwrap();
    assert!(res.is_err(), "the unread serve must be reset");
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! `FILE` streams (11 §11.4, §11.5).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use common::*;
use nibble_crypto::{DeviceId, Identity};
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{
    Capability, CapabilityUpdate, Error, ErrorCode, FileRequest, StreamHeader, StreamKind, envelope,
};
use nibble_transport::{
    CloseCode, FileItem, PullError, PullFailure, ServeError, SessionEnd, StreamCode,
    TransportConfig, TransportEvent, Via, default_caps,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const HASH: [u8; 32] = [0x5a; 32];

fn caps() -> Vec<Capability> {
    let mut caps = default_caps();
    caps.push(Capability {
        name: "file.push".into(),
        version: 1,
        params: Default::default(),
    });
    caps
}

fn cfg() -> TransportConfig {
    TransportConfig {
        default_caps: caps(),
        ..test_config(LOOPBACK4)
    }
}

/// `a` receives from `b`.
async fn pair(via: Via) -> (Node, Node) {
    let cfg = || match via {
        Via::Udp => cfg(),
        Via::Tcp => without_udp(cfg()),
    };
    let mut a = Node::start(cfg()).await;
    let mut b = Node::start(cfg()).await;
    link(&a, &b);
    assert_eq!(a.session_up(WAIT).await.via, via);
    b.session_up(WAIT).await;
    (a, b)
}

fn request(transfer_id: u64, offset: u64) -> FileRequest {
    FileRequest {
        offer_id: vec![1; 16],
        index: 0,
        offset,
        transfer_id,
    }
}

async fn next_request(n: &mut Node) -> (u64, FileRequest) {
    n.expect(WAIT, |e| match e {
        TransportEvent::Message {
            msg_id,
            body: envelope::Body::FileRequest(r),
            ..
        } => Some((*msg_id, r.clone())),
        _ => None,
    })
    .await
}

async fn start(
    a: &Node,
    b: &mut Node,
    tid: u64,
    size: u64,
) -> (mpsc::Receiver<FileItem>, mpsc::Sender<FileItem>) {
    let (tx, rx) = mpsc::channel(16);
    a.t.pull_file(b.device(), request(tid, 0), size, tx)
        .await
        .unwrap();
    assert_eq!(next_request(b).await.1.transfer_id, tid);
    let (stx, srx) = mpsc::channel(2);
    b.t.serve_file(a.device(), tid, size, srx).await.unwrap();
    (rx, stx)
}

/// Everything until the end: the number of bytes, and how it ended.
async fn drain(rx: &mut mpsc::Receiver<FileItem>) -> (u64, Option<FileItem>) {
    let mut n = 0;
    loop {
        match timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("an item")
        {
            Some(FileItem::Data(d)) => n += d.len() as u64,
            end => return (n, end),
        }
    }
}

fn feed(stx: mpsc::Sender<FileItem>, blocks: usize, block: usize) {
    tokio::spawn(async move {
        for _ in 0..blocks {
            if stx
                .send(FileItem::Data(vec![7; block].into()))
                .await
                .is_err()
            {
                return;
            }
        }
        let _ = stx.send(FileItem::End(HASH)).await;
    });
}

async fn ping(a: &Node, b: &Node) -> Duration {
    a.t.ping(b.device(), WAIT).await.unwrap()
}

#[tokio::test]
async fn files_of_several_sizes_over_udp_and_tcp() {
    for via in [Via::Udp, Via::Tcp] {
        let (a, mut b) = pair(via).await;
        for (tid, blocks, block) in [(1, 0, 0), (2, 1, 1), (3, 40, 256 << 10)] {
            let size = (blocks * block) as u64;
            let (mut rx, stx) = start(&a, &mut b, tid, size).await;
            feed(stx, blocks, block);
            assert_eq!(
                drain(&mut rx).await,
                (size, Some(FileItem::End(HASH))),
                "{via} {size}"
            );
        }
    }
}

/// The receiver's disk stops: nothing piles up and everything else on the connection goes on.
/// (The sender gives up after the stall timeout, 2 s here.)
#[tokio::test]
async fn a_receiver_that_does_not_take_holds_up_only_the_file() {
    let (a, mut b) = pair(Via::Udp).await;
    let size = 64u64 << 20;
    let (mut rx, stx) = start(&a, &mut b, 1, size).await;
    let sent = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let count = sent.clone();
    tokio::spawn(async move {
        for _ in 0..256 {
            let d = Bytes::from(vec![7; 256 << 10]);
            if stx.send(FileItem::Data(d)).await.is_err() {
                return;
            }
            count.fetch_add(256 << 10, std::sync::atomic::Ordering::Relaxed);
        }
        let _ = stx.send(FileItem::End(HASH)).await;
    });
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let taken = sent.load(std::sync::atomic::Ordering::Relaxed);
    assert!(taken <= 4 << 20, "{taken} bytes on their way");
    assert!(ping(&a, &b).await < Duration::from_millis(500));
    assert!(ping(&b, &a).await < Duration::from_millis(500));
    assert_eq!(drain(&mut rx).await, (size, Some(FileItem::End(HASH))));
}

#[tokio::test]
async fn dropping_the_channel_cancels_and_a_new_request_replaces() {
    let (a, mut b) = pair(Via::Udp).await;
    let (mut rx, stx) = start(&a, &mut b, 1, 1 << 30).await;
    feed(stx.clone(), 4096, 256 << 10);
    assert!(matches!(
        timeout(WAIT, rx.recv()).await.unwrap(),
        Some(FileItem::Data(_))
    ));
    drop(rx);
    timeout(WAIT, stx.closed())
        .await
        .expect("the sender notices");
    // The second is replaced by the third while it runs.
    let (_rx2, stx2) = start(&a, &mut b, 2, 1 << 30).await;
    feed(stx2.clone(), 4096, 256 << 10);
    let (mut rx3, stx3) = start(&a, &mut b, 3, 5).await;
    timeout(WAIT, stx2.closed())
        .await
        .expect("the older one ends");
    feed(stx3, 1, 5);
    assert_eq!(drain(&mut rx3).await, (5, Some(FileItem::End(HASH))));
}

#[tokio::test]
async fn errors_end_the_pull() {
    let (mut a, mut b) = pair(Via::Udp).await;
    // Refused with an `Error`.
    let (tx, mut rx) = mpsc::channel(16);
    a.t.pull_file(b.device(), request(1, 0), 5, tx.clone())
        .await
        .unwrap();
    let (ref_msg_id, _) = next_request(&mut b).await;
    b.t.send(
        a.device(),
        envelope::Body::Error(Error {
            code: ErrorCode::NotAvailable as i32,
            ref_msg_id,
            detail: String::new(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        drain(&mut rx).await.1,
        Some(FileItem::Failed(PullFailure::PeerError(4)))
    );
    // Given up in the middle, also when the source just goes away.
    for (tid, last) in [
        (2, Some(FileItem::Failed(PullFailure::Short))),
        (3, None::<FileItem>),
    ] {
        let (mut rx, stx) = start(&a, &mut b, tid, 1 << 20).await;
        stx.send(FileItem::Data(vec![1; 1000].into()))
            .await
            .unwrap();
        let first = timeout(WAIT, rx.recv()).await.unwrap();
        assert!(matches!(first, Some(FileItem::Data(_))));
        if let Some(l) = last {
            stx.send(l).await.unwrap();
        }
        drop(stx);
        assert_eq!(
            drain(&mut rx).await.1,
            Some(FileItem::Failed(PullFailure::Reset(
                StreamCode::NotAvailable
            )))
        );
    }
    // No answer at all: the stall timeout (2 s here).
    let (tx4, mut rx4) = mpsc::channel(16);
    a.t.pull_file(b.device(), request(4, 0), 5, tx4)
        .await
        .unwrap();
    assert_eq!(
        drain(&mut rx4).await.1,
        Some(FileItem::Failed(PullFailure::Stalled))
    );
    next_request(&mut b).await;
    // IDs increase, and nothing is served that was not asked for.
    assert_eq!(
        a.t.pull_file(b.device(), request(4, 0), 5, tx.clone())
            .await,
        Err(PullError::TransferId)
    );
    let (_stx, srx) = mpsc::channel(1);
    assert_eq!(
        b.t.serve_file(a.device(), 9, 5, srx).await,
        Err(ServeError::UnknownRequest)
    );
    // The session ends.
    let (mut rx5, stx5) = start(&a, &mut b, 5, 1 << 20).await;
    stx5.send(FileItem::Data(vec![1; 1000].into()))
        .await
        .unwrap();
    assert!(timeout(WAIT, rx5.recv()).await.unwrap().is_some());
    b.t.close_session(a.device(), nibble_transport::CloseCode::NoError);
    assert_eq!(
        drain(&mut rx5).await.1,
        Some(FileItem::Failed(PullFailure::SessionEnded))
    );
    a.expect(WAIT, |e| {
        matches!(e, TransportEvent::SessionDown { .. }).then_some(())
    })
    .await;
}

/// The message on its way overtakes the file: control and clipboard come first, also where the link is
/// slow and the file always has more to send.
#[tokio::test]
async fn control_messages_pass_a_file() {
    let (a, mut b) = pair(Via::Udp).await;
    let (mut rx, stx) = start(&a, &mut b, 1, 4 << 30).await;
    feed(stx, 16 << 10, 256 << 10);
    let taker = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        let t = Instant::now();
        ping(&b, &a).await;
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    taker.abort();
}

/// A node that receives, and a scripted sender.
async fn raw_sender() -> (Node, RawSession, DeviceId, Raw) {
    let mut n = Node::start(cfg()).await;
    let id = Identity::generate();
    n.pins.insert(id.public_key());
    n.t.set_peer(id.public_key(), None);
    let raw = Raw::new(id);
    let mut s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    let peer = n.session_up(WAIT).await.peer;
    // Without the capability: neither messages nor streams.
    let (tx, _rx) = mpsc::channel(1);
    assert_eq!(
        n.t.pull_file(peer, request(1, 0), 1, tx).await,
        Err(PullError::NotNegotiated)
    );
    let send = stream(&s, 1, 3, b"abc").await;
    assert_eq!(stopped(send).await, StreamCode::UnknownStreamKind);
    s.send_body(envelope::Body::CapUpdate(CapabilityUpdate { caps: caps() }))
        .await;
    n.expect(WAIT, |e| {
        matches!(e, TransportEvent::CapsChanged { .. }).then_some(())
    })
    .await;
    (n, s, peer, raw)
}

async fn stream(s: &RawSession, tid: u64, size: u64, data: &[u8]) -> quinn::SendStream {
    let mut send = s.conn.open_uni().await.unwrap();
    let mut buf = BytesMut::new();
    StreamHeader {
        kind: StreamKind::File as i32,
        transfer_id: tid,
        size,
    }
    .encode_frame(&mut buf)
    .unwrap();
    send.write_all(&buf).await.unwrap();
    let _ = send.write_all(data).await;
    send
}

async fn stopped(send: quinn::SendStream) -> StreamCode {
    let code = timeout(WAIT, send.stopped()).await.unwrap().unwrap();
    StreamCode::from_u64(code.expect("stopped").into_inner())
}

#[tokio::test]
async fn a_hostile_sender() {
    let (n, s, peer, _raw) = raw_sender().await;
    // Nobody asked.
    let send = stream(&s, 7, 3, b"abc").await;
    assert_eq!(stopped(send).await, StreamCode::Cancelled);
    // Another size than offered.
    let pull = async |tid: u64, size: u64| {
        let (tx, rx) = mpsc::channel(16);
        n.t.pull_file(peer, request(tid, 0), size, tx)
            .await
            .unwrap();
        rx
    };
    let mut rx = pull(1, 100).await;
    let send = stream(&s, 1, 101, &[0; 101]).await;
    assert_eq!(stopped(send).await, StreamCode::TooLarge);
    assert_eq!(
        drain(&mut rx).await,
        (0, Some(FileItem::Failed(PullFailure::SizeMismatch)))
    );
    // More bytes than announced: at most the announced ones are passed on.
    let mut rx = pull(2, 100).await;
    let send = stream(&s, 2, 100, &vec![0; 200_000]).await;
    assert_eq!(stopped(send).await, StreamCode::TooLarge);
    let (got, end) = drain(&mut rx).await;
    assert!(got <= 100);
    assert_eq!(end, Some(FileItem::Failed(PullFailure::TooLong)));
    // It ends before the hash.
    let mut rx = pull(3, 100).await;
    let mut send = stream(&s, 3, 100, &[0; 110]).await;
    send.finish().unwrap();
    assert_eq!(
        drain(&mut rx).await,
        (100, Some(FileItem::Failed(PullFailure::Short)))
    );
    // It stops in the middle.
    let mut rx = pull(4, 100).await;
    let send = stream(&s, 4, 100, &[0; 50]).await;
    assert_eq!(
        drain(&mut rx).await,
        (50, Some(FileItem::Failed(PullFailure::Stalled)))
    );
    assert_eq!(stopped(send).await, StreamCode::Cancelled);
}

#[tokio::test]
async fn requests_with_an_old_id_are_refused() {
    let (mut n, mut s, _peer, _raw) = raw_sender().await;
    s.send_body(envelope::Body::FileRequest(request(5, 0)))
        .await;
    next_request(&mut n).await;
    for tid in [0, 5, 4] {
        let id = s
            .send_body(envelope::Body::FileRequest(request(tid, 0)))
            .await;
        let code = s
            .read_until(WAIT, |e| match &e.body {
                Some(envelope::Body::Error(e)) if e.ref_msg_id == id => Some(e.code),
                _ => None,
            })
            .await;
        assert_eq!(code, Some(ErrorCode::BadRequest as i32));
    }
}

/// The sender leaves while it has as much on the way as it may: the other side still hears of it.
#[tokio::test]
async fn leaving_in_the_middle_of_sending_is_heard() {
    for leave in [false, true] {
        let deaf = Arc::new(AtomicBool::new(false));
        let mut a = Node::start(cfg()).await;
        let filter = deaf.clone();
        let mut b = Node::start(TransportConfig {
            datagram_filter: Some(Arc::new(move |_| !filter.load(Ordering::Relaxed))),
            ..cfg()
        })
        .await;
        link(&a, &b);
        a.session_up(WAIT).await;
        b.session_up(WAIT).await;
        let (_rx, stx) = start(&a, &mut b, 1, 64 << 20).await;
        // Without ACKs the window fills up.
        deaf.store(true, Ordering::Relaxed);
        feed(stx, 64, 1 << 20);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let want = if leave {
            b.t.shutdown().await;
            CloseCode::ShuttingDown
        } else {
            b.t.close_session(a.device(), CloseCode::Unpaired);
            CloseCode::Unpaired
        };
        let end = a
            .expect(WAIT, |e| match e {
                TransportEvent::SessionDown { reason, .. } => Some(*reason),
                _ => None,
            })
            .await;
        assert_eq!(end, SessionEnd::PeerClosed(want));
    }
}

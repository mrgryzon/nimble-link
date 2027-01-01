// SPDX-License-Identifier: GPL-3.0-or-later
//! `FS_RPC` streams (11 §11.9, §11.10).

mod common;

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use common::*;
use nibble_crypto::Identity;
use nibble_proto::message::{MessageReader, WireMessage};
use nibble_proto::v1::{
    Capability, CapabilityUpdate, FsEntry, FsEntryKind, FsReply, FsRequest, StreamHeader,
    StreamKind, envelope,
};
use nibble_transport::{
    FileItem, FsAnswer, FsError, FsList, PullError, PullFailure, StreamCode, TransportConfig,
    TransportEvent, default_caps,
};
use quinn::{ReadError, RecvStream, SendStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const HASH: [u8; 32] = [0x5a; 32];

fn caps(share: &str) -> Vec<Capability> {
    let mut caps = default_caps();
    caps.push(Capability {
        name: "file.browse".into(),
        version: 1,
        params: [("share".to_owned(), share.to_owned())].into(),
    });
    caps
}

fn cfg(share: &str) -> TransportConfig {
    let mut cfg = TransportConfig {
        default_caps: caps(share),
        ..test_config(LOOPBACK4)
    };
    cfg.timeouts.payload_stall = Duration::from_secs(1);
    cfg.timeouts.stream_header = Duration::from_secs(1);
    cfg
}

/// `a` looks at `b`, which shares; `b` may not look at `a`.
async fn pair() -> (Node, Node) {
    let mut a = Node::start(cfg("0")).await;
    let mut b = Node::start(cfg("1")).await;
    link(&a, &b);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    (a, b)
}

/// A raw client connected to a sharing node.
async fn raw_viewer(share: &str) -> (RawSession, Node) {
    let mut b = Node::start(cfg(share)).await;
    let id = Identity::generate();
    b.pins.insert(id.public_key());
    b.t.set_peer(id.public_key(), None);
    let raw = Raw::new(id);
    let mut s = RawSession::open(&raw, &b.pk(), b.addr()).await;
    b.session_up(WAIT).await;
    s.send_body(envelope::Body::CapUpdate(CapabilityUpdate {
        caps: caps("1"),
    }))
    .await;
    b.expect(WAIT, |e| {
        matches!(e, TransportEvent::CapsChanged { .. }).then_some(())
    })
    .await;
    (s, b)
}

fn request(path: &[&str]) -> FsRequest {
    FsRequest {
        folder: 7,
        path: path.iter().map(|s| (*s).into()).collect(),
        ..FsRequest::default()
    }
}

fn entry(name: &str) -> FsEntry {
    FsEntry {
        name: name.into(),
        kind: FsEntryKind::File as i32,
        size: 5,
        ..FsEntry::default()
    }
}

async fn call(n: &mut Node) -> (FsRequest, FsAnswer) {
    n.expect(WAIT, |e| match e {
        TransportEvent::FsRequest { request, call, .. } => {
            Some((request.clone(), call.take().expect("not taken")))
        }
        _ => None,
    })
    .await
}

fn failed(code: StreamCode) -> FsError {
    FsError::Failed(PullFailure::Reset(code))
}

fn wire(request: &FsRequest) -> BytesMut {
    let mut b = BytesMut::new();
    StreamHeader {
        kind: StreamKind::FsRpc as i32,
        ..StreamHeader::default()
    }
    .encode_frame(&mut b)
    .unwrap();
    request.encode_frame(&mut b).unwrap();
    b
}

/// The code the stream is reset with.
async fn reset_code(recv: &mut RecvStream) -> StreamCode {
    match timeout(WAIT, recv.read(&mut [0; 64])).await.unwrap() {
        Err(ReadError::Reset(c)) => StreamCode::from_u64(c.into_inner()),
        other => panic!("not reset: {other:?}"),
    }
}

#[tokio::test]
async fn a_list_and_every_way_to_refuse_it() {
    let (a, mut b) = pair().await;
    let peer = b.device();
    let req = request(&["x", "y"]);

    let (tx, rx) = mpsc::channel(1);
    let server = async {
        let (got, answer) = call(&mut b).await;
        assert_eq!(got, req);
        let feed = async {
            for i in 0..3 {
                let block = FsReply {
                    entries: vec![entry(&format!("f{i}")), entry("..")],
                    end: i == 2,
                    left_out: u32::from(i == 2),
                    ..FsReply::default()
                };
                tx.send(block).await.unwrap();
            }
        };
        let (sent, ()) = tokio::join!(answer.list(rx), feed);
        sent.unwrap();
    };
    let (list, ()) = tokio::join!(a.t.list_shared(peer, &req), server);
    let list = list.unwrap();
    assert_eq!(list.entries, ["f0", "f1", "f2"].map(entry));
    assert_eq!((list.left_out, list.more), (4, false));

    // Dropped, busy, and given up in the middle.
    for case in 0..3 {
        let server = async {
            let (_, answer) = call(&mut b).await;
            match case {
                0 => drop(answer),
                1 => answer.busy(),
                _ => {
                    let (tx, rx) = mpsc::channel(1);
                    let feed = async move {
                        let block = FsReply {
                            entries: vec![entry("a")],
                            ..FsReply::default()
                        };
                        tx.send(block).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    };
                    let (sent, ()) = tokio::join!(answer.list(rx), feed);
                    assert!(sent.is_err());
                }
            }
        };
        let (list, ()) = tokio::join!(a.t.list_shared(peer, &req), server);
        let code = if case == 1 {
            StreamCode::Busy
        } else {
            StreamCode::NotAvailable
        };
        assert_eq!(list, Err(failed(code)), "case {case}");
    }

    // The other direction is not on: nothing is even sent.
    assert_eq!(
        b.t.list_shared(a.device(), &req).await,
        Err(FsError::Start(PullError::NotNegotiated))
    );
}

#[tokio::test]
async fn a_file_from_an_offset() {
    let (a, mut b) = pair().await;
    let peer = b.device();
    let req = FsRequest {
        read: true,
        offset: 3,
        ..request(&["f"])
    };
    for (said, want) in [
        (10, Ok(())),
        (11, Err(FsError::Failed(PullFailure::SizeMismatch))),
    ] {
        let (tx, mut rx) = mpsc::channel(8);
        let (items, item_rx) = mpsc::channel(8);
        let server = async {
            let (got, answer) = call(&mut b).await;
            assert_eq!((got.read, got.offset), (true, 3));
            for i in [
                FileItem::Data(Bytes::from_static(b"3456789")),
                FileItem::End(HASH),
            ] {
                items.send(i).await.unwrap();
            }
            let _ = answer.file(said, item_rx).await;
        };
        let (got, ()) = tokio::join!(a.t.read_shared(peer, &req, 10, tx), server);
        assert_eq!(got, want);
        let mut data = Vec::new();
        let mut hash = None;
        while let Some(i) = rx.recv().await {
            match i {
                FileItem::Data(d) => data.extend_from_slice(&d),
                FileItem::End(h) => hash = Some(h),
                FileItem::Failed(e) => panic!("{e:?}"),
            }
        }
        if want.is_ok() {
            assert_eq!((data.as_slice(), hash), (&b"3456789"[..], Some(HASH)));
        } else {
            assert_eq!((data.len(), hash), (0, None));
        }
    }
}

#[tokio::test]
async fn the_viewer_goes_away() {
    let (a, mut b) = pair().await;
    let peer = b.device();
    let t = a.t.clone();
    let req = request(&[]);
    let look = tokio::spawn(async move { t.list_shared(peer, &req).await });
    let (_, answer) = call(&mut b).await;
    let (_tx, rx) = mpsc::channel(1);
    look.abort();
    // The answer ends although nothing was sent and nothing is missing.
    let end = timeout(Duration::from_millis(800), answer.list(rx)).await;
    assert_eq!(end.unwrap(), Err("not wanted any more".into()));
}

#[tokio::test]
async fn hostile_requests_are_reset() {
    let (s, mut b) = raw_viewer("1").await;
    let good = wire(&request(&["a"]));
    let mut kind = BytesMut::new();
    StreamHeader {
        kind: StreamKind::File as i32,
        transfer_id: 1,
        size: 1,
    }
    .encode_frame(&mut kind)
    .unwrap();
    let twice = [&good[..], &good[..]].concat();
    // A path string of 40 KiB: above the cap of the frame.
    let header = &wire(&FsRequest::default())[..3];
    let large = [header, &[0x80, 0xc0, 0x02][..]].concat();
    for (name, bytes, fin, code) in [
        ("kind", &kind[..], true, StreamCode::UnknownStreamKind),
        ("trailing", &twice[..], true, StreamCode::Cancelled),
        ("large", &large[..], false, StreamCode::TooLarge),
        ("cut", &good[..good.len() - 1], true, StreamCode::Cancelled),
        ("no fin", &good[..], false, StreamCode::Cancelled),
        ("nothing", &[][..], false, StreamCode::Cancelled),
    ] {
        let (mut send, mut recv) = s.conn.open_bi().await.unwrap();
        // An empty write would not open the stream.
        send.write_all(if bytes.is_empty() { &[2] } else { bytes })
            .await
            .unwrap();
        if fin {
            send.finish().unwrap();
        }
        assert_eq!(reset_code(&mut recv).await, code, "{name}");
    }
    b.quiet(Duration::from_millis(100), |e| {
        matches!(e, TransportEvent::FsRequest { .. })
    })
    .await;
    // Not a message at all: the connection ends, as for every other frame (03 §3.6).
    let (mut send, _recv) = s.conn.open_bi().await.unwrap();
    send.write_all(&[header, &[2, 0x12, 5]].concat())
        .await
        .unwrap();
    assert_eq!(close_code(&s.conn).await, Some(1));
}

#[tokio::test]
async fn without_the_permission_and_after_too_many() {
    let (s, mut b) = raw_viewer("0").await;
    let good = wire(&request(&["a"]));
    let mut opened = 0;
    // The same as without the capability, until it is a flood (07 §7.1).
    while let Ok((mut send, mut recv)) = s.conn.open_bi().await {
        let _ = send.write_all(&good).await;
        let _ = send.finish();
        match recv.read(&mut [0; 8]).await {
            Err(ReadError::Reset(c)) => {
                assert_eq!(c.into_inner(), 0x104);
                opened += 1;
            }
            _ => break,
        }
    }
    assert_eq!(opened, 5 * 330);
    assert_eq!(close_code(&s.conn).await, Some(6));
    b.quiet(Duration::from_millis(50), |e| {
        matches!(e, TransportEvent::FsRequest { .. })
    })
    .await;
}

/// The node looks at a raw peer, whose answer is `serve`'s.
async fn look<F: Future<Output = ()>>(
    serve: impl FnOnce(SendStream, RecvStream) -> F,
) -> Result<FsList, FsError> {
    let (s, b) = raw_viewer("0").await;
    let peer = b.t.sessions().await[0].0;
    let server = async {
        let (send, mut recv) = s.conn.accept_bi().await.unwrap();
        let got = recv.read_to_end(1 << 16).await.unwrap();
        let mut rest = &got[..];
        MessageReader::<StreamHeader>::new()
            .read(&mut rest)
            .unwrap()
            .unwrap();
        serve(send, recv).await;
    };
    let req = request(&[]);
    let (list, ()) = tokio::join!(b.t.list_shared(peer, &req), server);
    list
}

#[tokio::test]
async fn hostile_answers_are_bounded() {
    let block = |entries: Vec<FsEntry>, end| {
        let mut b = BytesMut::new();
        FsReply {
            entries,
            end,
            ..FsReply::default()
        }
        .encode_frame(&mut b)
        .unwrap();
        b
    };
    // A list without an end is cut, and the other side is told to stop.
    let endless = block(vec![entry("a"); 500], false);
    let list = look(|mut send, _recv| async move {
        while send.write_all(&endless).await.is_ok() {}
        let stopped = timeout(WAIT, send.stopped()).await.unwrap().unwrap();
        assert_eq!(stopped.map(|c| c.into_inner()), Some(0x100));
    })
    .await
    .unwrap();
    assert_eq!((list.entries.len(), list.more), (10_000, true));

    // One that just ends, garbage, and a frame above the cap.
    let open = block(vec![entry("a")], false);
    for (bytes, want) in [
        (open.to_vec(), FsError::Failed(PullFailure::Short)),
        (vec![2, 0x0a, 9], FsError::Invalid),
        (vec![0xff, 0xff, 0x7f], FsError::Invalid),
    ] {
        let list = look(|mut send, _recv| async move {
            let _ = send.write_all(&bytes).await;
            let _ = send.finish();
            let _ = send.stopped().await;
        })
        .await;
        assert_eq!(list, Err(want));
    }
}

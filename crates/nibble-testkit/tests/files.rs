// SPDX-License-Identifier: GPL-3.0-or-later
//! Files between real cores on loopback (11).

#![allow(clippy::print_stdout)]

mod common;

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use common::{Disk, incoming, make, names, no_partial, wait_bytes};
use nibble_core::{
    CoreConfig, DeviceKind, FREE_SPACE_RESERVE, FileAccess, FileFailure, FilePhase, FileSource,
    ListenPolicy, LocalFile, PeerGrantsChange, TransferId, Via,
};
use nibble_proto::WireMessage;
use nibble_proto::v1::{
    Capability, FileEntry, FileOffer, StreamHeader, StreamKind, envelope::Body,
};
use nibble_testkit::harness::{Net, Peer, pair, without_udp};
use nibble_testkit::raw::{Raw, RawSession, hello, stored_identity};

const KINDS: [DeviceKind; 2] = [DeviceKind::Desktop, DeviceKind::Laptop];

fn net() -> Net {
    net_with(|cfg| cfg)
}

fn net_with(f: impl Fn(CoreConfig) -> CoreConfig) -> Net {
    let net = Net::with(&KINDS, |_, cfg| f(cfg));
    pair(&net.peers[0], &net.peers[1]);
    net
}

fn send(from: &Peer, to: &Peer, paths: &[PathBuf]) -> TransferId {
    let files = paths
        .iter()
        .map(|p| Arc::new(LocalFile::new(p)) as Arc<dyn FileSource>)
        .collect();
    from.core().send_files(&to.id(), files).unwrap()
}

#[test]
fn several_files_both_ways_and_nothing_is_replaced() {
    for via in [Via::Udp, Via::Tcp] {
        let net = net_with(|cfg| match via {
            Via::Udp => cfg,
            Via::Tcp => without_udp(cfg),
        });
        let (a, b) = (&net.peers[0], &net.peers[1]);
        let src = net.root().join("src");
        let paths = [
            make(&src, "big.bin", 5_000_001),
            make(&src, "empty", 0),
            make(&src, "a.txt", 65_536),
            make(&src, ".hidden", 3),
        ];
        fs::set_permissions(&paths[2], fs::Permissions::from_mode(0o755)).unwrap();
        // The folder has a file with this name.
        make(&b.received(), "a.txt", 1);
        send(a, b, &paths);
        let (saved, failed) = b.wait_files(incoming);
        assert_eq!(saved, ["big.bin", "empty", "a (1).txt", "_.hidden"]);
        assert!(failed.is_empty(), "{failed:?}");
        let (sent, failed) = a.wait_files(|t| !t.incoming);
        assert_eq!((sent.len(), failed.len()), (4, 0));
        for (path, name) in paths.iter().zip(&saved) {
            let got = b.received().join(name);
            assert!(fs::read(path).unwrap() == fs::read(&got).unwrap(), "{name}");
            assert_eq!(
                fs::metadata(&got).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(fs::metadata(b.received().join("a.txt")).unwrap().len(), 1);
        no_partial(&b.received());
        // The other way, at the same time in both.
        send(b, a, &paths[..1]);
        send(a, b, &paths[..1]);
        assert_eq!(a.wait_files(incoming).0, ["big.bin"]);
        b.wait_until("the second offer", |o| {
            o.files
                .values()
                .filter(|t| t.incoming && t.done_files == t.names.len() as u32)
                .count()
                == 2
        });
        assert!(names(&b.received()).contains(&"big (1).bin".to_owned()));
        assert_eq!(a.core().diagnostics().sessions[0].via, via);
        a.wait_until("all is over", |_| a.core().file_transfers().is_empty());
    }
}

/// Resident memory of this process, in bytes.
fn rss() -> u64 {
    let s = fs::read_to_string("/proc/self/status").unwrap();
    let line = s.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}

/// More than 100 MB to a disk that is slower than the network: it is not collected in memory, and
/// text does not wait.
#[test]
fn a_large_file_needs_little_memory_and_does_not_hold_up_text() {
    const LEN: u64 = 160 << 20;
    let mut net = net();
    let disk = Disk::install(&mut net.peers[1], |d| d.delay.store(1, Ordering::Relaxed));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    let path = make(&net.root().join("src"), "large.bin", LEN);
    let before = rss();
    let start = Instant::now();
    send(a, b, std::slice::from_ref(&path));
    wait_bytes(b, 1);
    let (mut most, mut delays) = (0, Vec::new());
    let mut i = 0;
    while b.observe(|o| {
        o.files
            .values()
            .any(|t| !matches!(t.phase, FilePhase::Ended { .. }))
    }) {
        for (from, to) in [(a, b), (b, a)] {
            i += 1;
            let text = format!("text {i}");
            let t = Instant::now();
            from.copy(&text);
            to.wait_clipboard(&text);
            delays.push(t.elapsed());
        }
        most = most.max(rss().saturating_sub(before));
        std::thread::sleep(Duration::from_millis(30));
    }
    println!(
        "{} MiB in {:?}; memory grew by {} MiB; {} texts, slowest {:?}",
        LEN >> 20,
        start.elapsed(),
        most >> 20,
        delays.len(),
        delays.iter().max()
    );
    assert_eq!(b.wait_files(incoming).0, ["large.bin"]);
    assert_eq!(disk.written.load(Ordering::Relaxed), LEN);
    assert!(fs::read(&path).unwrap() == fs::read(b.received().join("large.bin")).unwrap());
    assert!(delays.len() >= 10, "too fast to tell");
    assert!(
        *delays.iter().max().unwrap() < Duration::from_secs(2),
        "{delays:?}"
    );
    // Both sides are in this process; with `cargo test` so are the other tests of this file.
    if std::env::var_os("NEXTEST").is_some() {
        assert!(most < 64 << 20, "{most}");
    }
}

/// The network stops in the middle; then the rest arrives, and only the rest.
#[test]
fn a_cut_connection_is_resumed() {
    const LEN: u64 = 40 << 20;
    for via in [Via::Udp, Via::Tcp] {
        let cut = Arc::new(AtomicBool::new(false));
        let mut net = net_with(|mut cfg| {
            cfg.transport.timeouts.idle = Duration::from_secs(2);
            if via == Via::Tcp {
                return without_udp(cfg);
            }
            let cut = cut.clone();
            let filter = move |_: SocketAddr| !cut.load(Ordering::Relaxed);
            cfg.transport.datagram_filter = Some(Arc::new(filter));
            cfg
        });
        // It stops halfway, or a busy computer is done before the connection is cut.
        let disk = Disk::install(&mut net.peers[1], |d| {
            d.hold.store(LEN / 2, Ordering::Relaxed)
        });
        let (a, b) = (&net.peers[0], &net.peers[1]);
        b.wait_connected(a.id());
        let path = make(&net.root().join("src"), "f", LEN);
        send(a, b, std::slice::from_ref(&path));
        wait_bytes(b, 5 << 20);
        match via {
            Via::Udp => cut.store(true, Ordering::Relaxed),
            Via::Tcp => a.core().set_listen_policy(ListenPolicy::Silent),
        }
        b.wait_disconnected(a.id());
        let have = disk.written.load(Ordering::Relaxed);
        assert!(have < LEN);
        assert!(names(&b.received())[0].ends_with(".part"));
        disk.hold.store(0, Ordering::Relaxed);
        cut.store(false, Ordering::Relaxed);
        a.core().set_listen_policy(ListenPolicy::Open);
        assert_eq!(b.wait_files(incoming).0, ["f"]);
        assert_eq!(a.wait_files(|t| !t.incoming).0, ["f"]);
        // No byte was written twice.
        assert_eq!(disk.written.load(Ordering::Relaxed), LEN);
        assert!(fs::read(&path).unwrap() == fs::read(b.received().join("f")).unwrap());
        assert_eq!(b.core().diagnostics().sessions[0].via, via);
    }
}

#[test]
fn a_receiver_that_restarts_continues() {
    const LEN: u64 = 40 << 20;
    let mut net = net();
    let src = net.root().join("src");
    let paths = [make(&src, "first", 10), make(&src, "f", LEN)];
    Disk::install(&mut net.peers[1], |d| d.delay.store(5, Ordering::Relaxed));
    net.peers[1].wait_connected(net.peers[0].id());
    let id = net.peers[0].id();
    // Also if the user is asked: not a second time.
    let change = PeerGrantsChange {
        files: Some(FileAccess::Ask),
        ..PeerGrantsChange::default()
    };
    net.peers[1].core().change_peer_grants(&id, change).unwrap();
    send(&net.peers[0], &net.peers[1], &paths);
    let b = &net.peers[1];
    let mut asked = None;
    b.wait_until("the question", |o| {
        asked = o
            .files
            .values()
            .find(|t| t.phase == FilePhase::Asking)
            .map(|t| t.id);
        asked.is_some()
    });
    assert!(names(&b.received()).is_empty());
    b.core().answer_files(asked.unwrap(), true);
    wait_bytes(b, 5 << 20);
    let disk = Disk::install(&mut net.peers[1], |_| {});
    let (a, b) = (&net.peers[0], &net.peers[1]);
    assert_eq!(b.wait_files(incoming).0, ["first", "f"]);
    assert_eq!(a.wait_files(|t| !t.incoming).0.len(), 2);
    let again = disk.written.load(Ordering::Relaxed);
    assert!(again <= LEN - (5 << 20), "{again}");
    assert_eq!(names(&b.received()), ["f", "first"]);
    assert!(fs::read(&paths[1]).unwrap() == fs::read(b.received().join("f")).unwrap());
}

#[test]
fn a_file_that_changes_is_not_stored() {
    let mut net = net();
    Disk::install(&mut net.peers[1], |d| d.delay.store(5, Ordering::Relaxed));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    let src = net.root().join("src");
    let paths = [
        make(&src, "f", 40 << 20),
        make(&src, "g", 10),
        make(&src, "h", 10),
    ];
    let id = send(a, b, &paths);
    wait_bytes(b, 1 << 20);
    // Same size, other content, in a part that was read already; and one before it is asked for.
    use std::os::unix::fs::FileExt;
    let f = fs::OpenOptions::new().write(true).open(&paths[0]).unwrap();
    f.write_all_at(b"x", 0).unwrap();
    fs::remove_file(&paths[1]).unwrap();
    let (saved, failed) = b.wait_files(incoming);
    assert_eq!(saved, ["h"]);
    assert_eq!(
        failed,
        [(0, FileFailure::Unavailable), (1, FileFailure::Unavailable)]
    );
    let (_, failed) = a.wait_files(|t| t.id == id);
    assert_eq!(
        failed,
        [(0, FileFailure::Changed), (1, FileFailure::Unreadable)]
    );
    no_partial(&b.received());
    assert_eq!(names(&b.received()), ["h"]);
}

#[test]
fn a_full_disk_ends_the_file_and_leaves_nothing() {
    const LEN: u64 = 150 << 20;
    let mut net = net();
    let disk = Disk::install(&mut net.peers[1], |_| {});
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    let path = make(&net.root().join("src"), "f", LEN);
    let written = || disk.written.swap(0, Ordering::Relaxed);
    let run = || {
        let id = send(a, b, std::slice::from_ref(&path));
        let (_, failed) = a.wait_files(|t| t.id == id);
        assert_eq!(failed, [(0, FileFailure::NoSpace)]);
        no_partial(&b.received());
    };
    // Not started if it would not leave the reserve.
    disk.free
        .store(FREE_SPACE_RESERVE + LEN - 1, Ordering::Relaxed);
    run();
    assert_eq!(written(), 0);
    // Something else fills the disk meanwhile: noticed before the reserve is gone for good.
    disk.free.store(FREE_SPACE_RESERVE + LEN, Ordering::Relaxed);
    disk.written.store(0, Ordering::Relaxed);
    disk.delay.store(2, Ordering::Relaxed);
    let id = send(a, b, std::slice::from_ref(&path));
    wait_bytes(b, 1);
    disk.free.store(FREE_SPACE_RESERVE + 1, Ordering::Relaxed);
    let (_, failed) = a.wait_files(|t| t.id == id);
    assert_eq!(failed, [(0, FileFailure::NoSpace)]);
    assert!(written() <= 66 << 20);
    no_partial(&b.received());
    // A quota: the write itself fails.
    disk.free.store(0, Ordering::Relaxed);
    disk.full.store(true, Ordering::Relaxed);
    run();
    assert!(names(&b.received()).is_empty());
}

#[test]
fn two_peers_at_once() {
    let mut net = Net::new(&[DeviceKind::Desktop; 3]);
    pair(&net.peers[0], &net.peers[1]);
    pair(&net.peers[0], &net.peers[2]);
    Disk::install(&mut net.peers[0], |d| d.delay.store(5, Ordering::Relaxed));
    let [r, a, b] = &net.peers[..] else { panic!() };
    r.wait_connected(a.id());
    r.wait_connected(b.id());
    // The same name from both.
    let from_a = make(&net.root().join("a"), "f", 20 << 20);
    let from_b = make(&net.root().join("b"), "f", 20 << 20 | 1);
    send(a, r, std::slice::from_ref(&from_a));
    send(b, r, std::slice::from_ref(&from_b));
    r.wait_until("both run", |o| {
        o.files
            .values()
            .filter(|t| t.phase == FilePhase::Running && t.done_bytes > 0)
            .count()
            == 2
    });
    let get = |p: &Peer| {
        let id = p.id();
        let (saved, _) = r.wait_files(|t| t.peer == id);
        fs::read(r.received().join(&saved[0])).unwrap()
    };
    assert!(get(a) == fs::read(from_a).unwrap());
    assert!(get(b) == fs::read(from_b).unwrap());
    assert_eq!(names(&r.received()), ["f", "f (1)"]);
}

#[test]
fn the_setting_of_a_peer_and_cancelling() {
    let mut net = net();
    Disk::install(&mut net.peers[1], |d| d.delay.store(5, Ordering::Relaxed));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    let set = |files| {
        let change = PeerGrantsChange {
            files: Some(files),
            ..PeerGrantsChange::default()
        };
        b.core().change_peer_grants(&a.id(), change).unwrap();
    };
    let path = make(&net.root().join("src"), "f", 60 << 20);
    let start = || {
        let id = send(a, b, std::slice::from_ref(&path));
        a.wait_until("it runs", |o| {
            o.files
                .get(&id)
                .is_some_and(|t| t.phase == FilePhase::Running && t.done_bytes > 0)
        });
        id
    };
    let why = |p: &Peer, id| p.wait_files(|t| t.id == id).1[0].1;
    // Cancelled by the sender, and by the receiver.
    let id = start();
    a.core().cancel_files(id);
    assert_eq!(why(a, id), FileFailure::Cancelled);
    assert_eq!(
        b.wait_files(incoming).1,
        [(0, FileFailure::CancelledByPeer)]
    );
    no_partial(&b.received());
    let id = start();
    b.wait_until("it runs here", |_| !b.core().file_transfers().is_empty());
    b.core().cancel_files(b.core().file_transfers()[0].id);
    assert_eq!(why(a, id), FileFailure::CancelledByPeer);
    no_partial(&b.received());
    // "Do not accept" stops it, and the next one is not even offered.
    let id = start();
    set(FileAccess::Off);
    assert_eq!(why(a, id), FileFailure::CancelledByPeer);
    no_partial(&b.received());
    let id = send(a, b, std::slice::from_ref(&path));
    assert_eq!(why(a, id), FileFailure::NotAccepted);
    // Ask, and say no.
    set(FileAccess::Ask);
    let id = send(a, b, std::slice::from_ref(&path));
    let mut asked = None;
    b.wait_until("the question", |o| {
        asked = o
            .files
            .values()
            .find(|t| t.phase == FilePhase::Asking)
            .map(|t| t.id);
        asked.is_some()
    });
    b.core().answer_files(asked.unwrap(), false);
    assert_eq!(why(a, id), FileFailure::Declined);
    // Unpairing.
    set(FileAccess::Save);
    let id = start();
    b.core().unpair(&a.id()).unwrap();
    assert_eq!(why(a, id), FileFailure::PeerRemoved);
    no_partial(&b.received());
    assert!(names(&b.received()).is_empty());
}

/// A paired device that does not keep to the rules.
#[test]
fn a_hostile_sender_writes_nothing_it_should_not() {
    let mut net = net();
    let v_pk = stored_identity(&net.peers[0].dir).public_key();
    let v_addr = net.peers[0].addr();
    net.peers[1].stop();
    let id = stored_identity(&net.peers[1].dir);
    let v = &net.peers[0];
    make(&v.received(), "mine", 4);
    let before = fs::read(v.received().join("mine")).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let raw = Raw::new(id);
        let mut hello = hello(0);
        if let Some(Body::Hello(h)) = &mut hello.body {
            h.caps.push(Capability {
                name: nibble_transport::caps::CAP_FILE_PUSH.into(),
                version: 1,
                params: [("dir".to_owned(), "both".to_owned())]
                    .into_iter()
                    .collect(),
            });
        }
        let mut s = RawSession::open_with(&raw, &v_pk, v_addr, &hello).await;
        let offer = |n: u8, name: &str, size| {
            Body::FileOffer(FileOffer {
                offer_id: vec![n; 16],
                files: vec![FileEntry {
                    name: name.into(),
                    size,
                }],
            })
        };
        for (n, name) in ["../evil", "/tmp/evil", "..", "a/b"].iter().enumerate() {
            s.send_body(offer(n as u8, name, 4)).await;
            let status = loop {
                if let Some(Body::FileAnswer(a)) = s.read().await.unwrap().body {
                    break a.status;
                }
            };
            assert_eq!(status, nibble_proto::v1::FileAnswerStatus::Invalid as i32);
        }
        // More than announced; a wrong hash (twice); then the right one under a name that exists.
        let hash = *blake3::hash(b"evil").as_bytes();
        let long = [b"evil".as_slice(), &hash, b"more"].concat();
        let wrong = [b"evil".as_slice(), &[0; 32]].concat();
        let right = [b"evil".as_slice(), &hash].concat();
        for (n, data) in [(10, &long), (11, &wrong), (12, &right)] {
            s.send_body(offer(n, "mine", 4)).await;
            loop {
                match s.read().await.unwrap().body {
                    Some(Body::FileRequest(r)) => {
                        let mut send = s.conn.open_uni().await.unwrap();
                        let mut buf = BytesMut::new();
                        let header = StreamHeader {
                            kind: StreamKind::File as i32,
                            transfer_id: r.transfer_id,
                            size: 4 - r.offset,
                        };
                        header.encode_frame(&mut buf).unwrap();
                        buf.extend_from_slice(&data[r.offset as usize..]);
                        let _ = send.write_all(&buf).await;
                        let _ = send.finish();
                    }
                    Some(Body::FileDone(d)) => {
                        let saved = nibble_proto::v1::FileDoneStatus::Saved as i32;
                        assert_eq!(d.status == saved, n == 12, "{n}: {}", d.status);
                        break;
                    }
                    _ => {}
                }
            }
        }
    });
    no_partial(&v.received());
    assert_eq!(names(&v.received()), ["mine", "mine (1)"]);
    assert_eq!(fs::read(v.received().join("mine")).unwrap(), before);
    assert_eq!(fs::read(v.received().join("mine (1)")).unwrap(), b"evil");
    let all = names(&v.dir).join(" ") + &names(net.root()).join(" ");
    assert!(!all.contains("evil"), "{all}");
}

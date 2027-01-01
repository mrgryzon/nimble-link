// SPDX-License-Identifier: GPL-3.0-or-later
//! Looking through shared folders between real cores on loopback (11 §11.8), and devices that do not
//! keep to the rules.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use common::{Disk, incoming, make, names, no_partial, wait_bytes};
use nibble_core::{
    BrowseError, DeviceId, DeviceKind, FileError, FileFailure, FilePhase, FolderBlock, FolderEntry,
    FolderReader, FolderSharing, ListenPolicy, LocalShares, OpenFile, PeerGrantsChange, PeerState,
    SendMode, ShareError, SharedRoot, TransferId, Via,
};
use nibble_proto::message::MessageReader;
use nibble_proto::v1::{
    Capability, FsEntry, FsEntryKind, FsReply, FsRequest, StreamHeader, StreamKind, envelope::Body,
};
use nibble_proto::{WireMessage, limits};
use nibble_testkit::harness::{Net, Peer, pair, without_udp};
use nibble_testkit::raw::{Raw, RawSession, hello, stored_identity};
use nibble_transport::StreamCode;

const WAIT: Duration = Duration::from_secs(20);

fn allow(sharer: &Peer, viewer: &Peer, on: bool) {
    let change = PeerGrantsChange {
        browse: Some(on),
        ..PeerGrantsChange::default()
    };
    sharer
        .core()
        .change_peer_grants(&viewer.id(), change)
        .unwrap();
}

/// Wait until `viewer` gets the list of shared folders of `sharer` (or not any more).
fn wait_allowed(viewer: &Peer, sharer: &Peer, on: bool) {
    let end = Instant::now() + WAIT;
    while viewer.browse(sharer.id(), 0, &[]).is_ok() != on {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Two paired devices; the first shares `Share`, which has `sub/f` of `len` bytes and `a.txt`.
fn shared(len: u64, via: Via) -> (Net, PathBuf, u32) {
    let net = Net::with(
        &[DeviceKind::Desktop, DeviceKind::Laptop],
        |_, cfg| match via {
            Via::Udp => cfg,
            Via::Tcp => without_udp(cfg),
        },
    );
    let (a, b) = (&net.peers[0], &net.peers[1]);
    pair(a, b);
    let share = net.root().join("Share");
    make(&share.join("sub"), "f", len);
    make(&share, "a.txt", 5);
    let folder = a.core().share_folder(share.to_str().unwrap()).unwrap();
    allow(a, b, true);
    wait_allowed(b, a, true);
    (net, share, folder.id)
}

fn copy(viewer: &Peer, sharer: &Peer, folder: u32, path: &[&str], f: &[(&str, u64)]) -> TransferId {
    let path = path.iter().map(|n| (*n).to_owned()).collect();
    let files = f.iter().map(|(n, s)| ((*n).to_owned(), *s)).collect();
    let core = viewer.core();
    core.copy_files(&sharer.id(), folder, path, files).unwrap()
}

#[test]
fn nothing_is_shown_until_the_user_allows_it() {
    for via in [Via::Udp, Via::Tcp] {
        let (net, share, id) = shared(3_000_001, via);
        let (a, b) = (&net.peers[0], &net.peers[1]);
        // The other direction was not turned on, although both sides know the other.
        make(&net.root().join("Other"), "x", 1);
        let other = net.root().join("Other");
        b.core().share_folder(other.to_str().unwrap()).unwrap();
        assert_eq!(a.browse(b.id(), 0, &[]), Err(BrowseError::NotShared));
        assert_eq!(b.core().diagnostics().peers[0].1.browse_requests, 0);

        let top = b.browse(a.id(), 0, &[]).unwrap();
        assert_eq!(top.entries.len(), 1);
        assert_eq!(
            (top.entries[0].name.as_str(), top.entries[0].id),
            ("Share", id)
        );
        let list = b.browse(a.id(), id, &[]).unwrap();
        let got: Vec<_> = list
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.folder, e.size))
            .collect();
        assert_eq!(got, [("sub", true, 0), ("a.txt", false, 5)]);
        assert!(!list.more && list.left_out == 0 && list.entries[1].modified_ms > 0);
        assert_eq!(b.browse(a.id(), id, &["sub"]).unwrap().entries[0].name, "f");
        // Copy: into the folder for received files, and nothing is replaced.
        make(&b.received(), "f", 1);
        let first = copy(b, a, id, &["sub"], &[("f", 3_000_001)]);
        assert_eq!(b.wait_files(|t| t.id == first).0, ["f (1)"]);
        let second = copy(b, a, id, &[], &[("a.txt", 5), ("gone", 1)]);
        let (saved, failed) = b.wait_files(|t| t.id == second);
        assert_eq!(saved, ["a.txt"]);
        assert_eq!(failed, [(1, FileFailure::Unavailable)]);
        assert!(
            fs::read(share.join("sub/f")).unwrap() == fs::read(b.received().join("f (1)")).unwrap()
        );
        no_partial(&b.received());
        // The one who shares sees that somebody looked, not a transfer.
        let c = a.counters(b.id());
        assert!(c.browse_requests >= 6 && c.last_browse_unix.is_some());
        assert!(a.observe(|o| o.files.is_empty()));
        // Off again, while connected.
        allow(a, b, false);
        wait_allowed(b, a, false);
        assert_eq!(b.browse(a.id(), id, &[]), Err(BrowseError::NotShared));
        let id = copy(b, a, id, &[], &[("a.txt", 5)]);
        let (_, failed) = b.wait_files(|t| t.id == id);
        assert_eq!(failed, [(0, FileFailure::Unavailable)]);
    }
}

#[test]
fn what_is_shared_survives_a_restart_and_can_be_removed() {
    let (mut net, share, id) = shared(10, Via::Udp);
    let link = net.root().join("link");
    symlink(&share, &link).unwrap();
    let a = &mut net.peers[0];
    let core = a.core();
    let e = core.share_folder(link.to_str().unwrap()).unwrap_err();
    assert_eq!(e, ShareError::Already);
    let dir = a.dir.clone();
    fs::create_dir_all(a.received()).unwrap();
    for (path, why) in [
        (dir.clone(), ShareError::Protected),
        (dir.join("received"), ShareError::Protected),
        (dir.parent().unwrap().to_path_buf(), ShareError::Protected),
    ] {
        assert_eq!(core.share_folder(path.to_str().unwrap()), Err(why));
    }
    let same = share.parent().unwrap().join("x/Share");
    fs::create_dir_all(&same).unwrap();
    let second = core.share_folder(same.to_str().unwrap()).unwrap();
    assert_eq!(second.name, "Share (2)");
    a.restart();
    assert_eq!(a.core().shared_folders().len(), 2);
    assert!(a.core().unshare_folder(second.id) && !a.core().unshare_folder(second.id));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    wait_allowed(b, a, true);
    let top = b.browse(a.id(), 0, &[]).unwrap();
    assert!(top.entries.len() == 1 && top.entries[0].id == id);
    let gone = b.browse(a.id(), second.id, &[]);
    assert_eq!(gone, Err(BrowseError::NotAvailable));
}

/// What was turned off must not come back with a restart because the disk failed for a moment.
#[test]
fn the_end_of_sharing_is_written_until_it_worked() {
    let (mut net, _, id) = shared(10, Via::Udp);
    let a = &net.peers[0];
    let file = a.dir.join("state.json");
    // Nothing can be renamed over a folder that is not empty.
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("x")).unwrap();
    assert!(a.core().unshare_folder(id));
    a.wait_until("the report", |o| {
        o.diag
            .iter()
            .any(|d| matches!(d, nibble_core::DiagnosticEvent::Storage { .. }))
    });
    fs::remove_dir_all(&file).unwrap();
    // Not by the stop, which writes it too.
    let end = Instant::now() + WAIT;
    while !file.exists() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(50));
    }
    net.peers[0].restart();
    assert!(net.peers[0].core().shared_folders().is_empty());
}

#[test]
fn a_cut_copy_goes_on_also_after_a_restart() {
    const LEN: u64 = 40 << 20;
    for restart in [false, true] {
        let (mut net, share, id) = shared(LEN, Via::Udp);
        let disk = Disk::install(&mut net.peers[1], |d| d.delay.store(5, Ordering::Relaxed));
        let (a, b) = (&net.peers[0], &net.peers[1]);
        b.wait_connected(a.id());
        copy(b, a, id, &["sub"], &[("f", LEN)]);
        wait_bytes(b, 5 << 20);
        let disk = if restart {
            Disk::install(&mut net.peers[1], |_| {})
        } else {
            a.core().set_listen_policy(ListenPolicy::Silent);
            b.wait_disconnected(a.id());
            disk.delay.store(0, Ordering::Relaxed);
            a.core().set_listen_policy(ListenPolicy::Open);
            disk
        };
        let b = &net.peers[1];
        assert_eq!(b.wait_files(incoming).0, ["f"]);
        // No byte was written twice.
        let written = disk.written.load(Ordering::Relaxed);
        if restart {
            assert!(written <= LEN - (5 << 20), "{written}");
        } else {
            assert_eq!(written, LEN);
        }
        let got = fs::read(b.received().join("f")).unwrap();
        assert!(fs::read(share.join("sub/f")).unwrap() == got);
        no_partial(&b.received());
    }
}

#[test]
fn a_copy_and_lists_do_not_hold_up_text() {
    const LEN: u64 = 60 << 20;
    let (mut net, share, id) = shared(LEN, Via::Udp);
    for i in 0..3000 {
        fs::write(share.join(format!("sub/{i}")), "").unwrap();
    }
    Disk::install(&mut net.peers[1], |d| d.delay.store(3, Ordering::Relaxed));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    b.wait_connected(a.id());
    wait_allowed(b, a, true);
    copy(b, a, id, &["sub"], &[("f", LEN)]);
    wait_bytes(b, 1);
    let (mut slowest, mut n) = (Duration::ZERO, 0);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                for _ in 0..5 {
                    let list = b.browse(a.id(), id, &["sub"]).unwrap();
                    assert!(list.entries.len() == 3001 && !list.more);
                }
            });
        }
        while b.observe(|o| o.files.values().any(|t| t.phase == FilePhase::Running)) {
            for (from, to) in [(a, b), (b, a)] {
                n += 1;
                let (text, start) = (format!("text {n}"), Instant::now());
                from.copy(&text);
                to.wait_clipboard(&text);
                slowest = slowest.max(start.elapsed());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    assert_eq!(b.wait_files(incoming).0, ["f"]);
    assert!(
        n >= 10 && slowest < Duration::from_secs(2),
        "{n} {slowest:?}"
    );
}

/// Shared folders on a disk that stops when told to, and one that lists for ever.
#[derive(Default)]
struct Slow {
    hang: AtomicBool,
    endless: AtomicBool,
    released: Mutex<bool>,
    bell: Condvar,
    waiting: AtomicUsize,
}

struct SlowShares(Arc<Slow>, LocalShares);

impl Slow {
    fn wait(&self) {
        if self.hang.load(Ordering::Relaxed) {
            self.waiting.fetch_add(1, Ordering::Relaxed);
            let r = self.released.lock().unwrap();
            let r = self.bell.wait_timeout_while(r, 3 * WAIT, |r| !*r).unwrap();
            drop(r);
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn release(&self) {
        self.hang.store(false, Ordering::Relaxed);
        *self.released.lock().unwrap() = true;
        self.bell.notify_all();
    }

    fn wait_for(&self, n: usize) {
        let end = Instant::now() + WAIT;
        while self.waiting.load(Ordering::Relaxed) != n {
            assert!(Instant::now() < end, "{n}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct Endless;

impl FolderReader for Endless {
    fn next(&self) -> Result<Option<FolderBlock>, FileError> {
        std::thread::sleep(Duration::from_millis(5));
        Ok(Some(FolderBlock {
            entries: vec![FolderEntry {
                name: "again".into(),
                folder: false,
                size: 1,
                modified_ms: 0,
            }],
            left_out: 0,
        }))
    }
}

impl FolderSharing for SlowShares {
    fn resolve(&self, folder: &str) -> Result<SharedRoot, ShareError> {
        self.1.resolve(folder)
    }
    fn list(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn FolderReader>, FileError> {
        self.0.wait();
        if self.0.endless.load(Ordering::Relaxed) {
            return Ok(Arc::new(Endless));
        }
        self.1.list(location, volume, path)
    }
    fn open(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn OpenFile>, FileError> {
        self.0.wait();
        self.1.open(location, volume, path)
    }
}

impl Slow {
    fn install(p: &mut Peer) -> Arc<Slow> {
        let slow = Arc::new(Slow::default());
        let shares = LocalShares::new([p.dir.clone()]);
        p.restart_with_sharing(Arc::new(SlowShares(slow.clone(), shares)));
        slow
    }
}

#[test]
fn a_disk_that_hangs_costs_only_the_slots_of_who_asks() {
    let (mut net, ..) = shared(10, Via::Udp);
    let slow = Slow::install(&mut net.peers[0]);
    let (a, b) = (&net.peers[0], &net.peers[1]);
    let id = a.core().shared_folders()[0].id;
    b.wait_connected(a.id());
    wait_allowed(b, a, true);
    slow.hang.store(true, Ordering::Relaxed);
    let core = b.core();
    let hung: Vec<_> = (0..3)
        .map(|_| core.browse(&a.id(), id, Vec::new()).unwrap())
        .collect();
    slow.wait_for(3);
    assert_eq!(b.browse(a.id(), 0, &[]), Err(BrowseError::Busy));
    // Giving up, or connecting again, does not free a thread that hangs.
    for id in hung {
        core.cancel_browse(id);
    }
    a.core().set_listen_policy(ListenPolicy::Silent);
    b.wait_disconnected(a.id());
    a.core().set_listen_policy(ListenPolicy::Open);
    b.wait_connected(a.id());
    let end = Instant::now() + WAIT;
    while b.browse(a.id(), 0, &[]) != Err(BrowseError::Busy) {
        assert!(Instant::now() < end);
    }
    a.copy("text");
    b.wait_clipboard("text");
    slow.release();
    wait_allowed(b, a, true);
}

#[test]
fn the_end_of_the_permission_ends_what_runs() {
    let (mut net, share, _) = shared(200 << 20, Via::Udp);
    let slow = Slow::install(&mut net.peers[0]);
    Disk::install(&mut net.peers[1], |d| d.delay.store(20, Ordering::Relaxed));
    let (a, b) = (&net.peers[0], &net.peers[1]);
    let mut id = a.core().shared_folders()[0].id;
    b.wait_connected(a.id());
    wait_allowed(b, a, true);
    slow.endless.store(true, Ordering::Relaxed);
    for how in 0..3 {
        let list = b.core().browse(&a.id(), id, Vec::new()).unwrap();
        let f = copy(b, a, id, &["sub"], &[("f", 200 << 20)]);
        b.wait_until("it runs", |o| {
            o.files.get(&f).is_some_and(|t| t.done_bytes > 0)
        });
        assert!(b.observe(|o| !o.browsed.contains_key(&list)));
        let start = Instant::now();
        match how {
            0 => allow(a, b, false),
            1 => assert!(a.core().unshare_folder(id)),
            _ => a.core().unpair(&b.id()).unwrap(),
        }
        b.wait_until("the end of the list", |o| o.browsed.contains_key(&list));
        let end = b.observe(|o| o.browsed[&list].clone());
        assert!(end.is_err(), "{end:?}");
        // The list alone would take its 30 s, and the file longer.
        assert!(start.elapsed() < Duration::from_secs(5));
        let (saved, failed) = b.wait_files(|t| t.id == f);
        assert!(saved.is_empty() && failed.len() == 1, "{how}");
        assert!(start.elapsed() < Duration::from_secs(15), "{how}");
        no_partial(&b.received());
        if how == 0 {
            allow(a, b, true);
            wait_allowed(b, a, true);
        } else if how == 1 {
            id = a.core().share_folder(share.to_str().unwrap()).unwrap().id;
        }
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn header() -> BytesMut {
    let mut b = BytesMut::new();
    let h = StreamHeader {
        kind: StreamKind::FsRpc as i32,
        ..StreamHeader::default()
    };
    h.encode_frame(&mut b).unwrap();
    b
}

fn browse_hello(share: &str) -> nibble_proto::v1::Envelope {
    let mut hello = hello(0);
    if let Some(Body::Hello(h)) = &mut hello.body {
        h.caps.push(Capability {
            name: nibble_transport::caps::CAP_FILE_BROWSE.into(),
            version: 1,
            params: [("share".to_owned(), share.to_owned())].into(),
        });
    }
    hello
}

/// What `viewer` knows about whether it may look into the folders of `sharer`.
fn may_browse(viewer: &Peer, sharer: DeviceId) -> Option<bool> {
    viewer.core().peer(&sharer).expect("paired").may_browse
}

#[test]
fn the_viewer_is_told_whether_it_may_look() {
    let (mut net, _, _) = shared(1, Via::Udp);
    let (a_id, b_id) = (net.peers[0].id(), net.peers[1].id());
    let (a, b) = (&net.peers[0], &net.peers[1]);
    // What the last event said, and what a question says now.
    let told = |want: Option<bool>| {
        b.wait_until("may_browse", |o| o.peers[&a_id].may_browse == want);
        assert_eq!(may_browse(b, a_id), want);
        assert_eq!(b.core().peers()[0].may_browse, want);
    };
    told(Some(true));
    // Another change of capabilities is no event of its own.
    let before = b.observe(|o| o.peer_events[&a_id]);
    let change = PeerGrantsChange {
        send: Some(SendMode::Never),
        ..PeerGrantsChange::default()
    };
    a.core().change_peer_grants(&b_id, change).unwrap();
    // Turned off while connected: that is one.
    allow(a, b, false);
    told(Some(false));
    assert_eq!(b.observe(|o| o.peer_events[&a_id]), before + 1);
    allow(a, b, true);
    told(Some(true));
    // The session ends.
    net.peers[0].stop();
    let b = &net.peers[1];
    b.wait_disconnected(a_id);
    assert_eq!(b.observe(|o| o.peers[&a_id].may_browse), None);
    assert_eq!(may_browse(b, a_id), None);
}

/// A device that does not advertise `file.browse` is an older one: nothing is known.
#[test]
fn a_device_without_browsing_has_no_answer() {
    let (mut net, _, _) = shared(1, Via::Udp);
    let v_pk = stored_identity(&net.peers[0].dir).public_key();
    let v_addr = net.peers[0].addr();
    let other = net.peers[1].id();
    net.peers[1].stop();
    let raw_id = stored_identity(&net.peers[1].dir);
    let a = &net.peers[0];
    a.wait_disconnected(other);
    // Waits without blocking the thread that drives the scripted client.
    let until = async |want: Option<Option<bool>>| {
        let end = Instant::now() + WAIT;
        loop {
            let p = a.core().peer(&other).expect("paired");
            let connected = p.state == PeerState::Connected;
            if connected == want.is_some() && p.may_browse == want.flatten() {
                return;
            }
            assert!(Instant::now() < end, "{want:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    rt().block_on(async {
        let raw = Raw::new(raw_id);
        for (hello, want) in [
            (hello(0), None),
            (browse_hello("0"), Some(false)),
            (browse_hello("1"), Some(true)),
        ] {
            let s = RawSession::open_with(&raw, &v_pk, v_addr, &hello).await;
            until(Some(want)).await;
            s.conn.close(0u32.into(), b"");
            until(None).await;
        }
    });
}

/// Ask with a scripted client; everything that comes, or the code of the reset.
async fn ask(s: &RawSession, r: &FsRequest) -> Result<Vec<u8>, StreamCode> {
    let (mut send, mut recv) = s.conn.open_bi().await.unwrap();
    let mut b = header();
    r.encode_frame(&mut b).unwrap();
    let _ = send.write_all(&b).await;
    let _ = send.finish();
    match tokio::time::timeout(WAIT, recv.read_to_end(10 << 20)).await {
        Ok(Ok(d)) => Ok(d),
        Ok(Err(quinn::ReadToEndError::Read(quinn::ReadError::Reset(c)))) => {
            Err(StreamCode::from_u64(c.into_inner()))
        }
        other => panic!("{other:?}"),
    }
}

/// A paired device that was allowed to look, and asks for everything else.
#[test]
fn a_hostile_viewer_gets_the_same_answer_to_everything() {
    let (mut net, share, id) = shared(10, Via::Udp);
    fs::write(net.root().join("secret"), "secret").unwrap();
    fs::write(share.join(".hidden"), "secret").unwrap();
    symlink(net.root().join("secret"), share.join("link")).unwrap();
    symlink(net.root(), share.join("up")).unwrap();
    symlink("a.txt", share.join("inside")).unwrap();
    let _socket = UnixListener::bind(share.join("socket")).unwrap();
    let made = Command::new("mkfifo").arg(share.join("pipe")).status();
    assert!(made.unwrap().success());
    // Needs a privilege: tested where the test has it.
    let _ = Command::new("mknod")
        .arg(share.join("device"))
        .args(["c", "1", "3"])
        .status();

    let v_pk = stored_identity(&net.peers[0].dir).public_key();
    let v_addr = net.peers[0].addr();
    let viewer = net.peers[1].id();
    net.peers[1].stop();
    let raw_id = stored_identity(&net.peers[1].dir);
    let a = &net.peers[0];
    let req = |path: &[&str], read| FsRequest {
        folder: id,
        path: path.iter().map(|n| (*n).to_owned()).collect(),
        read,
        offset: 0,
    };
    rt().block_on(async {
        let raw = Raw::new(raw_id);
        let s = RawSession::open_with(&raw, &v_pk, v_addr, &browse_hello("0")).await;
        // At most 30 at once: not faster than that here.
        let pace = || tokio::time::sleep(Duration::from_millis(40));
        let good = ask(&s, &req(&["sub", "f"], true)).await.unwrap();
        assert!(good.ends_with(blake3::hash(&fs::read(share.join("sub/f")).unwrap()).as_bytes()));
        let long = "n".repeat(256);
        let deep = ["d"; limits::MAX_FS_DEPTH + 1];
        for path in [
            &[".."][..],
            &["..", "secret"],
            &["sub", "..", "..", "secret"],
            &["../secret"],
            &["/etc/passwd"],
            &["/", "etc", "passwd"],
            &["sub/f"],
            &["a.txt\0"],
            &["."],
            &[""],
            &[".hidden"],
            &["link"],
            &["up"],
            &["up", "secret"],
            &["inside"],
            &["socket"],
            &["pipe"],
            &["device"],
            &["missing"],
            &["a.txt", "x"],
            &[&long],
            &deep,
        ] {
            for read in [true, false] {
                let got = ask(&s, &req(path, read)).await;
                assert_eq!(got, Err(StreamCode::NotAvailable), "{path:?} {read}");
                pace().await;
            }
        }
        for r in [
            req(&["sub"], true),
            req(&["a.txt"], false),
            req(&[], true),
            FsRequest {
                folder: id ^ 1,
                ..req(&[], false)
            },
            FsRequest {
                folder: 0,
                ..req(&["sub"], false)
            },
            FsRequest {
                offset: 6,
                ..req(&["a.txt"], true)
            },
            FsRequest {
                offset: u64::MAX,
                ..req(&["a.txt"], true)
            },
        ] {
            assert_eq!(ask(&s, &r).await, Err(StreamCode::NotAvailable), "{r:?}");
            pace().await;
        }
        // The list has none of it either.
        let list = ask(&s, &req(&[], false)).await.unwrap();
        for name in ["link", "up", "inside", "socket", "pipe", "device", "hidden"] {
            assert!(!list.windows(name.len()).any(|w| w == name.as_bytes()));
        }
        // The shared folder becomes a link to another one: gone.
        fs::rename(&share, share.with_file_name("Moved")).unwrap();
        symlink(share.with_file_name("Moved"), &share).unwrap();
        for read in [true, false] {
            let r = req(if read { &["a.txt"] } else { &[] }, read);
            assert_eq!(ask(&s, &r).await, Err(StreamCode::NotAvailable));
        }
        // As fast as it can: refused before it is looked at, and the session goes on.
        let mut busy = 0;
        for _ in 0..200 {
            busy += u32::from(ask(&s, &req(&[], false)).await == Err(StreamCode::Busy));
        }
        assert!(busy > 50, "{busy}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(ask(&s, &FsRequest::default()).await.is_ok());
        // Nothing but a request, and no request at all.
        let (mut send, mut recv) = s.conn.open_bi().await.unwrap();
        send.write_all(&header()).await.unwrap();
        send.finish().unwrap();
        assert!(recv.read(&mut [0; 9]).await.is_err());
    });
    assert!(a.counters(viewer).browse_requests > 200);
}

/// A paired device that says it shares, and answers with whatever it likes.
#[test]
fn a_hostile_sharer_writes_nothing_it_should_not() {
    let (mut net, _, id) = shared(10, Via::Udp);
    // The one who looks is peer 0 now.
    let v_pk = stored_identity(&net.peers[0].dir).public_key();
    let v_addr = net.peers[0].addr();
    let other = net.peers[1].id();
    net.peers[1].stop();
    let raw_id = stored_identity(&net.peers[1].dir);
    let v = &net.peers[0];
    make(&v.received(), "mine", 4);
    let file = |name: &str, size| FsEntry {
        name: name.into(),
        kind: FsEntryKind::File as i32,
        size,
        ..FsEntry::default()
    };
    let (ready, is_ready) = std::sync::mpsc::channel();
    std::thread::scope(|t| {
        let server = t.spawn(move || {
            rt().block_on(async {
                let raw = Raw::new(raw_id);
                let s = RawSession::open_with(&raw, &v_pk, v_addr, &browse_hello("1")).await;
                ready.send(()).unwrap();
                let hash = *blake3::hash(b"evil").as_bytes();
                // Until the other side closes the connection.
                while let Ok((mut send, mut recv)) = s.conn.accept_bi().await {
                    let data = recv.read_to_end(1 << 20).await.unwrap();
                    let mut chunk = &data[..];
                    MessageReader::<StreamHeader>::new()
                        .read(&mut chunk)
                        .unwrap()
                        .unwrap();
                    let r = MessageReader::<FsRequest>::new()
                        .read(&mut chunk)
                        .unwrap()
                        .unwrap();
                    let mut b = BytesMut::new();
                    let mut reply = |r: FsReply| r.encode_frame(&mut b).unwrap();
                    let last = r.path.last().map_or("", |n| n);
                    match last {
                        "endless" => {
                            let block = FsReply {
                                entries: vec![file("again", 1); 100],
                                ..FsReply::default()
                            };
                            loop {
                                let mut b = BytesMut::new();
                                block.encode_frame(&mut b).unwrap();
                                if send.write_all(&b).await.is_err() {
                                    break;
                                }
                            }
                            continue;
                        }
                        "bad" => {
                            let mut entries: Vec<FsEntry> =
                                ["..", "a/b", ".x", "", "a\nb", "a\u{202e}b"]
                                    .map(|n| file(n, 1))
                                    .into();
                            entries.push(file("large", u64::MAX));
                            entries.push(FsEntry {
                                kind: 9,
                                ..file("kind", 1)
                            });
                            entries.push(file("good", 1));
                            reply(FsReply {
                                entries,
                                end: true,
                                ..FsReply::default()
                            });
                        }
                        "cut" => reply(FsReply {
                            entries: vec![file("a", 1)],
                            ..FsReply::default()
                        }),
                        // Files of 4 bytes, says the list.
                        "bigger" | "mine" | "long" | "short" | "wrong" => {
                            reply(FsReply {
                                size: if last == "bigger" { 5 } else { 4 },
                                ..FsReply::default()
                            });
                            let rest = &b"evil"[r.offset as usize..];
                            b.extend_from_slice(if last == "short" { b"e" } else { rest });
                            if last != "short" {
                                b.extend_from_slice(&if last == "wrong" { [0; 32] } else { hash });
                            }
                            if last == "long" {
                                b.extend_from_slice(b"more");
                            }
                        }
                        _ => b.extend_from_slice(&[0xff; 100]),
                    }
                    let _ = send.write_all(&b).await;
                    let _ = send.finish();
                }
            });
        });
        is_ready.recv_timeout(WAIT).unwrap();
        v.wait_connected(other);
        let list = v.browse(other, id, &["endless"]).unwrap();
        assert!(list.more && list.entries.len() == limits::MAX_FS_ENTRIES);
        let list = v.browse(other, id, &["bad"]).unwrap();
        assert!(list.entries.len() == 1 && list.left_out == 8);
        for path in ["cut", "noise"] {
            assert_eq!(v.browse(other, id, &[path]), Err(BrowseError::Invalid));
        }
        // Names that could lead elsewhere never get that far.
        for name in ["../evil", "..", "/tmp/evil", "a/b", ".profile"] {
            let files = vec![(name.to_owned(), 4)];
            assert!(v.core().copy_files(&other, id, Vec::new(), files).is_err());
        }
        for (name, want) in [
            ("bigger", Some(FileFailure::Changed)),
            ("long", Some(FileFailure::Unavailable)),
            ("short", Some(FileFailure::Unavailable)),
            ("wrong", Some(FileFailure::Corrupt)),
            ("noise", Some(FileFailure::Unavailable)),
            ("mine", None),
        ] {
            let files = vec![(name.to_owned(), 4)];
            let t = v.core().copy_files(&other, id, Vec::new(), files).unwrap();
            let (_, failed) = v.wait_files(|f| f.id == t);
            assert_eq!(failed.first().map(|f| f.1), want, "{name}");
        }
        no_partial(&v.received());
        assert_eq!(names(&v.received()), ["mine", "mine (1)"]);
        assert_eq!(fs::read(v.received().join("mine (1)")).unwrap(), b"evil");
        v.core().unpair(&other).unwrap();
        server.join().unwrap();
    });
}

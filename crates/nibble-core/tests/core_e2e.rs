// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests of the core API: real loopback transports, temporary data directories, no
//! mDNS on the host network (discovery off or platform-fed).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nibble_core::pairing::{InitiatorEvent, PairFailure, ResponderEvent};
use nibble_core::{
    AdvertisedInstance, BindAddr, ClipSource, Core, CoreConfig, CoreError, CoreListener,
    CoreStatus, DeviceId, DeviceKind, DiagnosticEvent, DiscoveryMode, FileSecretStore,
    ListenPolicy, LocalClip, LocalInterface, NetworkEvent, NoHooks, PairingAdvertisement,
    PairingUpdate, PeerGrants, PeerGrantsChange, PeerInfo, PeerState, PlatformDiscoveryEvent,
    PlatformHooks, RecvMode, RemoteClip, RemovalReason, SecretError, SendMode, Sensitivity,
    SkipReason, SubmitResult, WaitingClip,
};
use nibble_transport::dial::DialTiming;
use nibble_transport::{Timeouts, TransportConfig};

const WAIT: Duration = Duration::from_secs(15);

#[derive(Debug)]
enum Ev {
    Clip(RemoteClip),
    Waiting(Vec<WaitingClip>),
    Peer(PeerInfo),
    Removed(DeviceId, RemovalReason),
    Pairing(PairingUpdate),
    Status(CoreStatus),
    Diag(DiagnosticEvent),
}

struct Rec(Mutex<mpsc::Sender<Ev>>);

impl Rec {
    fn send(&self, e: Ev) {
        let _ = self.0.lock().unwrap().send(e);
    }
}

impl CoreListener for Rec {
    fn on_remote_clip(&self, clip: RemoteClip) {
        self.send(Ev::Clip(clip));
    }
    fn on_waiting_clips(&self, clips: Vec<WaitingClip>) {
        self.send(Ev::Waiting(clips));
    }
    fn on_peer_state(&self, peer: PeerInfo) {
        self.send(Ev::Peer(peer));
    }
    fn on_peer_removed(&self, peer: DeviceId, reason: RemovalReason) {
        self.send(Ev::Removed(peer, reason));
    }
    fn on_pairing(&self, update: PairingUpdate) {
        self.send(Ev::Pairing(update));
    }
    fn on_status(&self, status: CoreStatus) {
        self.send(Ev::Status(status));
    }
    fn on_diagnostic(&self, event: DiagnosticEvent) {
        self.send(Ev::Diag(event));
    }
}

#[derive(Default)]
struct Hooks {
    adverts: Mutex<Vec<Option<AdvertisedInstance>>>,
    browsing: Mutex<Option<bool>>,
    pairing_adverts: Mutex<Vec<Option<PairingAdvertisement>>>,
    pairing_browsing: Mutex<Option<bool>>,
}

impl PlatformHooks for Hooks {
    fn set_discovery_advertisement(&self, instance: Option<AdvertisedInstance>) {
        self.adverts.lock().unwrap().push(instance);
    }
    fn set_discovery_browsing(&self, on: bool) {
        *self.browsing.lock().unwrap() = Some(on);
    }
    fn set_pairing_advertisement(&self, adv: Option<PairingAdvertisement>) {
        self.pairing_adverts.lock().unwrap().push(adv);
    }
    fn set_pairing_browsing(&self, on: bool) {
        *self.pairing_browsing.lock().unwrap() = Some(on);
    }
}

fn config(dir: &Path, name: &str) -> CoreConfig {
    CoreConfig {
        data_dir: Some(dir.to_path_buf()),
        name: Some(name.into()),
        bind: BindAddr::Specific("127.0.0.1".parse().unwrap()),
        discovery: DiscoveryMode::None,
        loopback_dev: true,
        transport: TransportConfig {
            timeouts: Timeouts {
                handshake: Duration::from_secs(3),
                hello: Duration::from_secs(2),
                stream_header: Duration::from_secs(2),
                payload_stall: Duration::from_secs(5),
                ..Timeouts::default()
            },
            dial: DialTiming {
                hi_grace_ms: 300,
                hi_jitter_ms: 100,
                stagger_ms: 50,
                backoff_initial_ms: 100,
                backoff_max_ms: 1_000,
                ..DialTiming::default()
            },
            ..TransportConfig::default()
        },
        ..CoreConfig::default()
    }
}

struct Node {
    core: Core,
    rx: mpsc::Receiver<Ev>,
    backlog: VecDeque<Ev>,
    dir: PathBuf,
    name: String,
}

impl Node {
    fn open(dir: &Path, name: &str) -> Result<Node, CoreError> {
        Self::open_with(config(dir, name), Arc::new(NoHooks))
    }

    fn open_with(cfg: CoreConfig, hooks: Arc<dyn PlatformHooks>) -> Result<Node, CoreError> {
        let dir = cfg.data_dir.clone().unwrap();
        let name = cfg.name.clone().unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        let secrets = Arc::new(FileSecretStore::in_data_dir(&dir)?);
        let core = Core::new(cfg, secrets, Arc::new(Rec(Mutex::new(tx))), hooks)?;
        Ok(Node {
            core,
            rx,
            backlog: VecDeque::new(),
            dir,
            name,
        })
    }

    /// Open and start; waits for `Started`.
    fn start(dir: &Path, name: &str) -> Node {
        let mut n = Self::open(dir, name).expect("core");
        n.run();
        n
    }

    fn run(&mut self) {
        self.core.start();
        self.wait(|e| matches!(e, Ev::Status(CoreStatus::Started { .. })).then_some(()));
    }

    fn id(&self) -> DeviceId {
        self.core.identity().device_id
    }

    /// The next event matching `f` (earlier non-matching events stay queued).
    fn wait<T>(&mut self, f: impl FnMut(&Ev) -> Option<T>) -> T {
        match self.wait_for(WAIT, f) {
            Some(t) => t,
            None => panic!(
                "{}: no matching event within {WAIT:?}; got {:#?}",
                self.name, self.backlog
            ),
        }
    }

    fn wait_for<T>(&mut self, wait: Duration, mut f: impl FnMut(&Ev) -> Option<T>) -> Option<T> {
        if let Some(i) = self.backlog.iter().position(|e| f(e).is_some()) {
            let e = self.backlog.remove(i).unwrap();
            return f(&e);
        }
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(e) => {
                    if let Some(t) = f(&e) {
                        return Some(t);
                    }
                    self.backlog.push_back(e);
                }
                Err(_) => return None,
            }
        }
    }

    fn connected_to(&mut self, peer: DeviceId) {
        if self
            .core
            .peer(&peer)
            .is_some_and(|p| p.state == PeerState::Connected)
        {
            return;
        }
        self.wait(|e| match e {
            Ev::Peer(p) if p.id == peer && p.state == PeerState::Connected => Some(()),
            _ => None,
        });
    }

    fn copy(&self, text: &str) {
        assert_eq!(
            self.core.submit_local_clip(LocalClip::text(text)),
            SubmitResult::Queued
        );
    }

    fn receive(&mut self, text: &str) -> RemoteClip {
        self.wait(|e| match e {
            Ev::Clip(c) if c.text() == Some(text) => Some(c.clone()),
            _ => None,
        })
    }

    fn shutdown(self) -> (PathBuf, String) {
        let Node {
            core, dir, name, ..
        } = self;
        core.shutdown(Duration::from_secs(5));
        (dir, name)
    }
}

/// `r` opens a window, `i` pairs from its URI; both see the result and connect.
fn pair(r: &mut Node, i: &mut Node) {
    r.core.open_pairing_window().unwrap();
    let uri = r.wait(|e| match e {
        Ev::Pairing(PairingUpdate::WindowOpened { uri, expires_in }) => {
            assert!(*expires_in > Duration::ZERO);
            Some(uri.expose().to_owned())
        }
        _ => None,
    });
    let handle = i.core.pair_from_uri(&uri).unwrap();
    let info = i.wait(|e| match e {
        Ev::Pairing(PairingUpdate::Initiator {
            handle: h,
            event: InitiatorEvent::Finished(res),
        }) if *h == handle => Some(res.clone()),
        _ => None,
    });
    let info = info.expect("pairing succeeds");
    assert!(info.peer_confirmed, "R closed with PAIRED");
    assert_eq!(info.peer.pk.device_id(), r.id());
    assert_eq!(
        info.own_fingerprint.short(),
        i.core.identity().fingerprint_short
    );
    let rinfo = r.wait(|e| match e {
        Ev::Pairing(PairingUpdate::Responder(ResponderEvent::Paired { info, .. })) => {
            Some(info.clone())
        }
        _ => None,
    });
    assert_eq!(rinfo.peer.pk.device_id(), i.id());
    assert_eq!(
        rinfo.peer_fingerprint.short(),
        i.core.identity().fingerprint_short
    );
    let (rid, iid) = (r.id(), i.id());
    r.connected_to(iid);
    i.connected_to(rid);
    // The first session confirmed the initiator's entry (a simultaneous dial may replace the
    // session for a moment, so the state can be Offline again, but never Unconfirmed).
    assert_ne!(i.core.peer(&rid).unwrap().state, PeerState::Unconfirmed);
}

/// Wait until every node has `n` sessions and none of them changes for a while. Right after
/// pairing, a session may be down for a moment: if the higher ID dialed first, the lower ID's
/// connection replaces it (dial rule, 03 §3.4).
fn settled_sessions(nodes: &[&Node], n: usize) {
    const SETTLE: Duration = Duration::from_millis(500);
    let sessions = || -> Vec<_> {
        nodes
            .iter()
            .map(|node| {
                let mut s: Vec<_> = node
                    .core
                    .diagnostics()
                    .sessions
                    .into_iter()
                    .map(|s| (s.peer, s.remote, s.we_dialed))
                    .collect();
                s.sort_by_key(|s| s.0.to_string());
                s
            })
            .collect()
    };
    let deadline = Instant::now() + WAIT;
    let (mut last, mut since) = (sessions(), Instant::now());
    while !(last.iter().all(|s| s.len() == n) && since.elapsed() >= SETTLE) {
        assert!(Instant::now() < deadline, "no {n} sessions each: {last:?}");
        std::thread::sleep(Duration::from_millis(20));
        let now = sessions();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
}

fn dirs(n: usize) -> (tempfile::TempDir, Vec<PathBuf>) {
    let root = tempfile::tempdir().unwrap();
    let v = (0..n)
        .map(|i| root.path().join(format!("node{i}")))
        .collect();
    (root, v)
}

#[test]
fn two_cores_pair_sync_and_survive_restart() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "alpha");
    let mut b = Node::start(&d[1], "beta");
    pair(&mut a, &mut b);
    assert_eq!(a.core.peers().len(), 1);
    assert_eq!(b.core.peer(&a.id()).unwrap().name, "alpha");
    assert_eq!(a.core.peer(&b.id()).unwrap().name, "beta");

    a.copy("hello from alpha");
    let c = b.receive("hello from alpha");
    assert_eq!(c.from, a.id());
    assert_eq!(c.id.origin, a.id());
    assert!(!c.sensitive);
    b.copy("hello from beta");
    assert_eq!(a.receive("hello from beta").from, b.id());

    // Restart both over the same directories: same identities, no re-pairing.
    let (aid, bid) = (a.id(), b.id());
    let (da, na) = a.shutdown();
    let (db, nb) = b.shutdown();
    let mut a = Node::start(&da, &na);
    let mut b = Node::start(&db, &nb);
    assert_eq!((a.id(), b.id()), (aid, bid));
    a.connected_to(bid);
    b.connected_to(aid);
    a.copy("after restart");
    b.receive("after restart");
    b.copy("after restart, reply");
    a.receive("after restart, reply");
    // Item counters continue after the reserved block (05 §5.1).
    a.copy("counter check");
    let c = b.receive("counter check");
    assert!(c.id.counter > 1000, "counter {}", c.id.counter);
}

#[test]
fn three_core_mesh_without_forwarding() {
    let (_root, d) = dirs(3);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    let mut c = Node::start(&d[2], "c");
    pair(&mut a, &mut b);
    pair(&mut a, &mut c);
    pair(&mut b, &mut c);
    let (aid, bid, cid) = (a.id(), b.id(), c.id());
    for n in [&a, &b, &c] {
        assert_eq!(n.core.peers().len(), 2);
    }
    // Each pair has its own direct session.
    settled_sessions(&[&a, &b, &c], 2);

    a.copy("from a");
    assert_eq!(b.receive("from a").from, aid);
    assert_eq!(c.receive("from a").from, aid);
    c.copy("from c");
    assert_eq!(a.receive("from c").from, cid);
    assert_eq!(b.receive("from c").from, cid);
    // Let any (wrong) forwarding happen before checking.
    std::thread::sleep(Duration::from_millis(500));

    let counters = |n: &Node, peer: DeviceId| {
        n.core
            .diagnostics()
            .peers
            .into_iter()
            .find(|(p, _)| *p == peer)
            .map(|(_, c)| c)
            .unwrap_or_default()
    };
    // B never offered anything (it copied nothing): not A's item to C, not C's to A.
    assert_eq!(counters(&b, cid).offers_sent, 0);
    assert_eq!(counters(&b, aid).offers_sent, 0);
    assert_eq!(counters(&c, bid).offers_received, 0);
    assert_eq!(counters(&a, bid).offers_received, 0);
    // Every node got exactly one offer from each origin that copied.
    assert_eq!(counters(&b, aid).offers_received, 1);
    assert_eq!(counters(&c, aid).offers_received, 1);
    assert_eq!(counters(&a, cid).offers_received, 1);
    for n in [&a, &b, &c] {
        for (_, k) in n.core.diagnostics().peers {
            assert_eq!(k.foreign_offers, 0);
        }
    }
    // No echo: nothing more arrives.
    assert!(
        b.wait_for(Duration::from_millis(300), |e| matches!(e, Ev::Clip(_))
            .then_some(()))
            .is_none()
    );
}

#[test]
fn unpair_removes_both_sides() {
    let (_root, d) = dirs(3);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    let mut c = Node::start(&d[2], "c");
    pair(&mut a, &mut b);
    pair(&mut a, &mut c);
    let (aid, bid, cid) = (a.id(), b.id(), c.id());
    let disc_before = std::fs::read(d[0].join("secrets/disc-key")).unwrap();

    a.core.unpair(&bid).unwrap();
    a.wait(|e| matches!(e, Ev::Removed(p, RemovalReason::Local) if *p == bid).then_some(()));
    b.wait(|e| matches!(e, Ev::Removed(p, RemovalReason::ByPeer) if *p == aid).then_some(()));
    assert!(a.core.peer(&bid).is_none());
    assert!(b.core.peer(&aid).is_none());
    assert_eq!(a.core.unpair(&bid), Err(CoreError::UnknownPeer));
    // A rotated its discovery key (02 §2.5 step 3); C (still paired) keeps its session.
    let disc_after = std::fs::read(d[0].join("secrets/disc-key")).unwrap();
    assert_ne!(disc_before, disc_after);
    assert!(d[0].join("secrets/disc-key-prev").exists());
    assert_eq!(a.core.peer(&cid).unwrap().state, PeerState::Connected);
    // C learns A's new key through DiscoveryKeyUpdate (06 §6.5) and keeps the old one for the
    // overlap. The update may come right after the session-start one: it is deferred, not lost.
    let c_secret = d[2]
        .join("secrets")
        .join(format!("peer-{}-disc", aid.to_machine()));
    let deadline = Instant::now() + WAIT;
    loop {
        let stored = std::fs::read(&c_secret).unwrap();
        if stored[1..33] == disc_after[..] {
            assert_eq!(stored[33], 1, "previous key kept");
            assert_eq!(&stored[34..66], &disc_before[..]);
            break;
        }
        assert!(Instant::now() < deadline, "C never got A's new key");
        std::thread::sleep(Duration::from_millis(50));
    }
    a.copy("still synced");
    c.receive("still synced");
    // Persisted: B is gone after a restart, and its disc-key secret is deleted.
    let peer_secret = format!("peer-{}-disc", bid.to_machine());
    assert!(!d[0].join("secrets").join(&peer_secret).exists());
    let (da, na) = a.shutdown();
    let a = Node::start(&da, &na);
    assert!(a.core.peer(&bid).is_none());
    assert!(a.core.peer(&cid).is_some());
}

/// SR2-06: an unpair whose write to `peers.json` fails keeps the peer removed in memory,
/// retries, names the peer when the retry fails too, and is stored by a later write.
#[test]
fn failed_unpair_write_is_retried_and_reported() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    // The data directory becomes read-only: atomic writes (temp file + rename) fail.
    std::fs::set_permissions(&d[0], std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(d[0].join("probe"), b"x").is_ok() {
        // Running as root: permissions do not apply; nothing to test here.
        std::fs::set_permissions(&d[0], std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    a.core.unpair(&bid).unwrap();
    a.wait(|e| matches!(e, Ev::Removed(p, RemovalReason::Local) if *p == bid).then_some(()));
    assert!(a.core.peer(&bid).is_none(), "removed in memory");
    let problem = a.wait(|e| match e {
        Ev::Diag(DiagnosticEvent::UnpairNotPersisted { peer, problem }) if *peer == bid => {
            Some(problem.clone())
        }
        _ => None,
    });
    assert!(problem.contains("peers.json"), "{problem}");
    assert!(
        a.core
            .diagnostics()
            .last_errors
            .iter()
            .any(|e| e.contains(&bid.to_string()) && e.contains("did not stick")),
        "the error names the peer"
    );
    // Still in the file, still removed in memory; the pin is gone (B cannot connect).
    let on_disk = std::fs::read_to_string(d[0].join("peers.json")).unwrap();
    assert!(on_disk.contains(&b.core.identity().public_key.to_b64url()));
    assert!(a.core.peer(&bid).is_none());
    // Writable again: the retry when the core stops stores the removal.
    std::fs::set_permissions(&d[0], std::fs::Permissions::from_mode(0o700)).unwrap();
    let (da, na) = a.shutdown();
    let a = Node::start(&da, &na);
    assert!(a.core.peer(&bid).is_none(), "unpair stuck after the retry");
}

#[test]
fn revoked_peer_is_rejected_at_the_tls_handshake() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let (aid, bid) = (a.id(), b.id());
    // B is offline when A removes it, so B still has A pinned.
    let (db, nb) = b.shutdown();
    a.core.unpair(&bid).unwrap();
    a.wait(|e| matches!(e, Ev::Removed(p, RemovalReason::Local) if *p == bid).then_some(()));

    let mut b = Node::start(&db, &nb);
    // B dials A with its old pin; A refuses B's key in the handshake.
    a.wait(|e| match e {
        Ev::Diag(DiagnosticEvent::PinFailure { kind, .. }) => {
            assert_eq!(*kind, nibble_core::PinFailure::UnknownClient);
            Some(())
        }
        _ => None,
    });
    assert!(a.core.diagnostics().pin_failures >= 1);
    // Trust never changes because of a TLS failure or a discovery event (02 §2.6).
    b.core.on_discovery(PlatformDiscoveryEvent::Resolved {
        instance: "abcdefghijklmnopqrstuvwxyz".into(),
        addrs: vec!["10.255.255.1:4000".parse().unwrap()],
    });
    b.core.on_network(NetworkEvent::Changed);
    assert!(
        b.wait_for(Duration::from_secs(2), |e| match e {
            Ev::Peer(p) if p.id == aid && p.state == PeerState::Connected => Some(()),
            Ev::Removed(..) => Some(()),
            _ => None,
        })
        .is_none(),
        "no session and no removal"
    );
    assert!(b.core.peer(&aid).is_some(), "B still trusts A");
    assert!(a.core.peer(&bid).is_none());
    assert!(a.core.diagnostics().sessions.is_empty());
}

#[test]
fn large_text_goes_over_the_pull_path() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    for (i, size) in [16 * 1024 + 1, 200 * 1024, 1 << 20].into_iter().enumerate() {
        let text: String = (0..size)
            .map(|k| char::from(b'a' + ((k * 7 + i) % 26) as u8))
            .collect();
        a.copy(&text);
        let got = b.receive(&text);
        assert_eq!(got.text().map_or(0, str::len), size);
    }
    let served = a
        .core
        .diagnostics()
        .peers
        .into_iter()
        .find(|(p, _)| *p == bid)
        .unwrap()
        .1
        .pulls_served;
    assert_eq!(served, 3, "all three went over pull streams");
    // Above the local send limit: not synced, and the caller is told.
    let too_big = "x".repeat((1 << 20) + 1);
    assert_eq!(
        a.core.submit_local_clip(LocalClip::text(too_big)),
        SubmitResult::Skipped(SkipReason::TooLarge {
            size: (1 << 20) + 1
        })
    );
}

#[test]
fn local_policy_checks() {
    let (_root, d) = dirs(1);
    let a = Node::open(&d[0], "a").unwrap();
    assert_eq!(
        a.core.submit_local_clip(LocalClip::text("x")),
        SubmitResult::Skipped(SkipReason::NotRunning)
    );
    let mut a = a;
    a.run();
    let s = |c: LocalClip| a.core.submit_local_clip(c);
    assert_eq!(
        s(LocalClip::text("")),
        SubmitResult::Skipped(SkipReason::Empty)
    );
    assert_eq!(
        s(LocalClip::text("see nibble://pair?v=1&pk=x")),
        SubmitResult::Skipped(SkipReason::PairingUri)
    );
    assert_eq!(
        s(LocalClip {
            own_write: true,
            ..LocalClip::text("x")
        }),
        SubmitResult::Skipped(SkipReason::OwnWrite)
    );
    assert_eq!(
        s(LocalClip {
            excluded_from_remote: true,
            ..LocalClip::text("x")
        }),
        SubmitResult::Skipped(SkipReason::Excluded)
    );
    assert_eq!(
        s(LocalClip {
            sensitivity: nibble_core::Sensitivity::Sensitive,
            ..LocalClip::text("pw")
        }),
        SubmitResult::Skipped(SkipReason::Sensitive)
    );
    assert_eq!(s(LocalClip::text("ok")), SubmitResult::Queued);
    // Pairing links are checked before anything is queued.
    assert!(matches!(
        a.core.pair_from_uri("http://example.com"),
        Err(CoreError::InvalidLink(_))
    ));
    a.core.open_pairing_window().unwrap();
    let uri = a.wait(|e| match e {
        Ev::Pairing(PairingUpdate::WindowOpened { uri, .. }) => Some(uri.expose().to_owned()),
        _ => None,
    });
    assert_eq!(a.core.pair_from_uri(&uri), Err(CoreError::OwnLink));
    a.core.cancel_pairing();
    a.wait(|e| {
        matches!(
            e,
            Ev::Pairing(PairingUpdate::Responder(
                ResponderEvent::WindowClosed { .. }
            ))
        )
        .then_some(())
    });
    assert!(a.core.add_manual_address(None, "not an address").is_err());
    assert!(a.core.add_manual_address(None, "8.8.8.8:53").is_err());
    assert!(a.core.add_manual_address(None, "127.0.0.1:5000").is_ok());
}

#[test]
fn start_stop_are_idempotent_and_restartable() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    a.core.start(); // already running: nothing happens
    assert!(a.core.is_running());
    let port = a.core.diagnostics().local_addr.unwrap().port();
    assert!(a.core.diagnostics().per_install_port);
    a.core.stop();
    a.core.stop();
    a.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    assert!(
        a.wait_for(Duration::from_millis(300), |e| {
            matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(())
        })
        .is_none(),
        "one Stopped only"
    );
    assert!(!a.core.is_running());
    assert_eq!(a.core.open_pairing_window(), Err(CoreError::NotRunning));
    a.run();
    // Same per-install port after a restart.
    assert_eq!(a.core.diagnostics().local_addr.unwrap().port(), port);
    // A second core on the same directory is refused.
    assert_eq!(
        Node::open(&d[0], "again").err(),
        Some(CoreError::DataDirInUse)
    );
    // Settings: kind and name are persisted.
    let mut s = a.core.settings();
    s.kind = DeviceKind::Phone;
    s.name = "renamed".into();
    a.core.set_settings(s.clone()).unwrap();
    assert!(
        a.core
            .set_settings(nibble_core::Settings {
                name: " ".into(),
                ..a.core.settings()
            })
            .is_err()
    );
    // SR2-08: too broad extra local prefixes are refused (03 §3.1); a narrow one is kept.
    for bad in ["0.0.0.0/0", "::/0", "10.0.0.0/7", "2000::/3"] {
        assert!(
            matches!(
                a.core.set_settings(nibble_core::Settings {
                    extra_local_prefixes: vec![
                        "100.64.0.0/10".parse().unwrap(),
                        bad.parse().unwrap()
                    ],
                    ..s.clone()
                }),
                Err(CoreError::InvalidSetting(_))
            ),
            "{bad}"
        );
    }
    let overlay: nibble_core::IpPrefix = "100.64.0.0/10".parse().unwrap();
    a.core
        .set_settings(nibble_core::Settings {
            extra_local_prefixes: vec![overlay],
            ..s
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let (dir, _) = a.shutdown();
    let mut cfg = config(&dir, "ignored");
    cfg.name = None;
    let a = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
    assert_eq!(a.core.identity().kind, DeviceKind::Phone);
    assert_eq!(a.core.identity().name, "renamed");
    assert_eq!(a.core.settings().extra_local_prefixes, vec![overlay]);
}

#[test]
fn rebind_while_stopped_sets_the_address_of_the_next_start() {
    let (_root, d) = dirs(1);
    let mut a = Node::start(&d[0], "a");
    let first = a.core.diagnostics().local_addr.unwrap();
    a.core.stop();
    a.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    let addr = "::1".parse().unwrap();
    a.core.on_network(NetworkEvent::Rebind { addr });
    a.run();
    let second = a.core.diagnostics().local_addr.unwrap();
    assert_eq!(second.ip(), addr);
    assert_eq!(second.port(), first.port());
}

#[cfg(unix)]
#[test]
fn insecure_or_corrupt_state() {
    use std::os::unix::fs::PermissionsExt;
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    let (da, na) = a.shutdown();
    let (db, nb) = b.shutdown();

    // A world-readable identity is refused, not replaced.
    let id_file = da.join("secrets/identity");
    std::fs::set_permissions(&id_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        Node::open(&da, &na).err(),
        Some(CoreError::Secrets(SecretError::InsecurePermissions {
            key: "identity".into()
        }))
    );
    std::fs::set_permissions(&id_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Bad peer entries are dropped and reported; the good one survives.
    let peers_file = da.join("peers.json");
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&peers_file).unwrap()).unwrap();
    let arr = v["peers"].as_array_mut().unwrap();
    arr.push(serde_json::json!({"pk": "garbage", "name": "x", "kind": 1}));
    arr.push(serde_json::json!("not an object"));
    std::fs::write(&peers_file, serde_json::to_vec(&v).unwrap()).unwrap();
    std::fs::set_permissions(&peers_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut a = Node::open(&da, &na).unwrap();
    let problems = std::iter::from_fn(|| {
        a.wait_for(Duration::from_millis(500), |e| match e {
            Ev::Diag(DiagnosticEvent::Storage { problem }) => Some(problem.clone()),
            _ => None,
        })
    })
    .count();
    assert_eq!(problems, 2);
    assert!(a.core.peer(&bid).is_some());
    a.run();
    let mut b = Node::start(&db, &nb);
    a.connected_to(bid);
    a.copy("still works");
    b.receive("still works");
    let (da, na) = a.shutdown();
    drop(b);

    // A peer store that does not parse: set aside, reported, empty, no panic.
    std::fs::write(&peers_file, b"{{{{").unwrap();
    std::fs::set_permissions(&peers_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut a = Node::open(&da, &na).unwrap();
    a.wait(|e| matches!(e, Ev::Diag(DiagnosticEvent::Storage { .. })).then_some(()));
    assert!(a.core.peers().is_empty());
    assert!(da.join("peers.json.corrupt").exists());
    // A peer store readable by others is refused like a secret.
    let (da, na) = a.shutdown();
    std::fs::write(&peers_file, b"{\"version\":1,\"peers\":[]}").unwrap();
    std::fs::set_permissions(&peers_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut a = Node::open(&da, &na).unwrap();
    a.wait(|e| matches!(e, Ev::Diag(DiagnosticEvent::Storage { .. })).then_some(()));
    // Files the core writes are 0600 in a 0700 directory.
    a.run();
    a.core
        .set_peer_grants(&bid, PeerGrants::default())
        .unwrap_err();
    let (da, _) = a.shutdown();
    assert_eq!(
        std::fs::metadata(&da).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for f in [
        "state.json",
        "addrs.json",
        "secrets/identity",
        "secrets/disc-key",
    ] {
        let m = std::fs::metadata(da.join(f)).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o600, "{f}");
    }
}

/// Commands queued on a core that is dropped right away survive if it is flushed first.
#[test]
fn flush_keeps_queued_commands() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    a.shutdown();

    let reopen = || Node::open(&d[0], "a").unwrap();
    let flush_and_drop = |n: Node| {
        assert!(n.core.flush(WAIT));
        drop(n);
    };
    for i in 0..20 {
        let grants = PeerGrants {
            send: (i % 2 == 0).into(),
            ..PeerGrants::default()
        };
        let n = reopen();
        n.core.set_peer_grants(&bid, grants).unwrap();
        flush_and_drop(n);
        assert_eq!(reopen().core.peer(&bid).unwrap().grants, grants, "{i}");

        let name = format!("name {i}");
        let n = reopen();
        let mut settings = n.core.settings();
        settings.name = name.clone();
        n.core.set_settings(settings).unwrap();
        flush_and_drop(n);
        // Not `reopen`: a configured name wins over the stored one.
        let mut cfg = config(&d[0], "a");
        cfg.name = None;
        let stored = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
        assert_eq!(stored.core.settings().name, name, "{i}");
    }
    let n = reopen();
    n.core.unpair(&bid).unwrap();
    flush_and_drop(n);
    assert!(reopen().core.peer(&bid).is_none());
}

/// Each partial change builds on the ones before it, also before the core has applied them.
#[test]
fn quick_partial_grant_changes_all_land() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    let change = |c: PeerGrantsChange| a.core.change_peer_grants(&bid, c).unwrap();
    // Each change is an fsync: enough rounds that the core lags behind the calls, no more.
    for i in 0..20 {
        let on = i % 2 == 0;
        change(PeerGrantsChange {
            send: Some(on.into()),
            ..PeerGrantsChange::default()
        });
        change(PeerGrantsChange {
            recv: Some(on.into()),
            ..PeerGrantsChange::default()
        });
        change(PeerGrantsChange {
            send_sensitive: Some(on),
            ..PeerGrantsChange::default()
        });
        change(PeerGrantsChange {
            recv_sensitive: Some(on),
            ..PeerGrantsChange::default()
        });
    }
    // The last round turned everything off; turn one back on.
    change(PeerGrantsChange {
        recv: Some(RecvMode::Auto),
        ..PeerGrantsChange::default()
    });
    assert!(a.core.flush(WAIT));
    assert_eq!(
        a.core.peer(&bid).unwrap().grants,
        PeerGrants {
            send: SendMode::Never,
            recv: RecvMode::Auto,
            send_sensitive: false,
            recv_sensitive: false,
        }
    );
}

#[test]
fn api_calls_never_block() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    let mut worst = Duration::ZERO;
    let mut time = |f: &dyn Fn()| {
        let t = Instant::now();
        f();
        worst = worst.max(t.elapsed());
    };
    let big = "y".repeat(300 * 1024);
    let start = Instant::now();
    let mut i = 0u32;
    while start.elapsed() < Duration::from_secs(2) {
        i += 1;
        time(&|| {
            a.core
                .submit_local_clip(LocalClip::text(format!("{big}{i}")));
        });
        time(&|| {
            b.core.submit_local_clip(LocalClip::text(format!("b{i}")));
        });
        time(&|| drop(a.core.peers()));
        time(&|| drop(a.core.diagnostics()));
        time(&|| drop(b.core.identity()));
        time(&|| a.core.set_peer_grants(&bid, PeerGrants::default()).unwrap());
        time(&|| a.core.on_network(NetworkEvent::Changed));
        time(&|| a.core.add_manual_address(Some(bid), "127.0.0.1:9").unwrap());
        time(&|| a.core.cancel_pairing());
        time(&|| a.core.set_keep_alive(Duration::from_secs(25)));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        worst < Duration::from_millis(100),
        "worst call took {worst:?}"
    );
    // Still healthy afterwards.
    b.connected_to(a.id());
    a.copy("final");
    b.receive("final");
}

#[test]
fn external_discovery_drives_the_platform_hooks() {
    let (_root, d) = dirs(1);
    let hooks = Arc::new(Hooks::default());
    let mut cfg = config(&d[0], "phone");
    cfg.discovery = DiscoveryMode::External;
    cfg.kind = Some(DeviceKind::Phone);
    let mut a = Node::open_with(cfg, hooks.clone()).unwrap();
    a.run();
    assert_eq!(a.core.identity().kind, DeviceKind::Phone);
    // The hooks are called from the event thread; give it a moment.
    let deadline = Instant::now() + WAIT;
    while hooks.browsing.lock().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*hooks.browsing.lock().unwrap(), Some(true));
    let ad = hooks.adverts.lock().unwrap().last().cloned().flatten();
    let ad = ad.expect("advertised");
    assert_eq!(ad.port, a.core.diagnostics().local_addr.unwrap().port());
    assert_eq!(a.core.diagnostics().discovery_backend, "external");
    a.core.stop();
    a.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    assert_eq!(a.core.diagnostics().discovery_backend, "none");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*hooks.browsing.lock().unwrap(), Some(false));
    assert_eq!(hooks.adverts.lock().unwrap().last().cloned(), Some(None));
}

/// Interface filter: the platform's [`PlatformHooks::local_interfaces`] replaces the OS
/// list. The "system" here has a Wi-Fi address and a docker-like bridge on a public-range
/// prefix; the hook filters the bridge out like the Linux daemon does, so its address is not
/// put into pairing links and its prefix is not on-link (a manual address in it is refused).
/// Readmitting it (as an `extra_local_prefixes` entry would) makes it on-link again.
#[test]
fn platform_interface_filter_is_used_for_links_and_on_link_checks() {
    struct IfaceHooks {
        admit_bridge: Mutex<bool>,
    }
    impl PlatformHooks for IfaceHooks {
        fn local_interfaces(&self) -> Option<Vec<LocalInterface>> {
            let system = [
                ("wlan0", "192.168.77.20", 24),
                ("docker0", "198.51.100.1", 24),
            ];
            let admit = *self.admit_bridge.lock().unwrap();
            Some(
                system
                    .iter()
                    .filter(|(name, _, _)| admit || !name.starts_with("docker"))
                    .map(|(name, ip, len)| LocalInterface {
                        name: (*name).into(),
                        ip: ip.parse().unwrap(),
                        prefix_len: *len,
                    })
                    .collect(),
            )
        }
    }

    let d = tempfile::tempdir().unwrap();
    let hooks = Arc::new(IfaceHooks {
        admit_bridge: Mutex::new(false),
    });
    let cfg = CoreConfig {
        bind: BindAddr::Wildcard,
        port: Some(0),
        loopback_dev: false,
        ..config(d.path(), "filtered")
    };
    let mut n = Node::open_with(cfg, hooks.clone()).unwrap();
    n.run();

    n.core.open_pairing_window().unwrap();
    let uri = n.wait(|e| match e {
        Ev::Pairing(PairingUpdate::WindowOpened { uri, .. }) => Some(uri.expose().to_owned()),
        _ => None,
    });
    let parsed = nibble_crypto::PairingUri::parse(&uri).unwrap();
    let ips: Vec<std::net::IpAddr> = parsed.addrs.iter().map(|a| a.ip()).collect();
    assert_eq!(
        ips,
        vec!["192.168.77.20".parse::<std::net::IpAddr>().unwrap()],
        "only the filtered list is advertised, never the bridge or a real OS address"
    );
    n.core.cancel_pairing();

    // 198.51.100.0/24 is not a built-in local range: only on-link would make it local.
    assert_eq!(
        n.core.add_manual_address(None, "198.51.100.7:4000"),
        Err(CoreError::InvalidAddress),
        "the filtered bridge is not on-link"
    );
    *hooks.admit_bridge.lock().unwrap() = true;
    assert_eq!(n.core.add_manual_address(None, "198.51.100.7:4000"), Ok(()));
    n.shutdown();
}

/// SR3-03: a forgotten item is not offered to a peer that comes back.
#[test]
fn forgotten_item_is_not_offered_after_a_reconnect() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let bid = b.id();
    let (db, nb) = b.shutdown();
    a.wait(|e| {
        matches!(e, Ev::Peer(p) if p.id == bid && p.state == PeerState::Offline).then_some(())
    });
    a.copy("copied while b was away");
    a.core.forget_own(false);
    assert!(a.core.flush(WAIT));

    let mut b = Node::start(&db, &nb);
    settled_sessions(&[&a, &b], 1);
    assert!(
        b.wait_for(Duration::from_millis(500), |e| matches!(e, Ev::Clip(_))
            .then_some(()))
            .is_none()
    );
    a.copy("copied later");
    b.receive("copied later");
}

// ----- by hand (05 §5.5, §5.7) -----

fn set_modes(n: &Node, peer: DeviceId, send: SendMode, recv: RecvMode) {
    let change = PeerGrantsChange {
        send: Some(send),
        recv: Some(recv),
        ..PeerGrantsChange::default()
    };
    n.core.change_peer_grants(&peer, change).unwrap();
    assert!(n.core.flush(WAIT));
}

fn send_by_hand(n: &Node, text: &str) {
    let clip = LocalClip {
        source: ClipSource::Manual,
        ..LocalClip::text(text)
    };
    assert_eq!(n.core.submit_local_clip(clip), SubmitResult::Queued);
}

/// Wait for the list that holds exactly one item, this text.
fn waiting(n: &mut Node, text: &str) -> WaitingClip {
    n.wait(|e| match e {
        Ev::Waiting(l) => match l.as_slice() {
            [w] if w.text() == Some(text) => Some(w.clone()),
            _ => None,
        },
        _ => None,
    })
}

fn none_waiting(n: &mut Node) {
    n.wait(|e| matches!(e, Ev::Waiting(l) if l.is_empty()).then_some(()));
    assert!(n.core.waiting_clips().is_empty());
}

/// The clips that arrived, without the ones already taken from the backlog.
fn clips(n: &mut Node) -> Vec<String> {
    let mut all = Vec::new();
    while let Some(c) = n.wait_for(Duration::from_millis(300), |e| match e {
        Ev::Clip(c) => Some(c.text().unwrap_or_default().to_owned()),
        _ => None,
    }) {
        all.push(c);
    }
    all
}

#[test]
fn by_hand_and_automatic_peers_at_once_and_offline() {
    let (_root, d) = dirs(3);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    let mut c = Node::start(&d[2], "c");
    pair(&mut a, &mut b);
    pair(&mut a, &mut c);
    settled_sessions(&[&a], 2);
    let (bid, cid) = (b.id(), c.id());
    set_modes(&a, bid, SendMode::Manual, RecvMode::Auto);

    a.copy("copied");
    send_by_hand(&a, "sent");
    c.receive("copied");
    c.receive("sent");
    b.receive("sent");
    // By hand with the content that was just copied.
    a.copy("same");
    c.receive("same");
    send_by_hand(&a, "same");
    b.receive("same");
    assert!(clips(&mut b).is_empty());
    // The other direction is as before.
    b.copy("from b");
    a.receive("from b");

    // While both are away: the by-hand peer gets what was sent, the other the last copy.
    let (db, nb) = b.shutdown();
    let (dc, nc) = c.shutdown();
    offline(&mut a, bid);
    offline(&mut a, cid);
    send_by_hand(&a, "sent while away");
    a.copy("copied while away");
    let mut b = Node::start(&db, &nb);
    let mut c = Node::start(&dc, &nc);
    b.receive("sent while away");
    c.receive("copied while away");
    assert!(clips(&mut b).is_empty());

    // From by hand to automatic: only what is copied from now on. It survives a restart of the
    // session too.
    a.copy("before the change");
    c.receive("before the change");
    set_modes(&a, bid, SendMode::Auto, RecvMode::Auto);
    b.shutdown();
    offline(&mut a, bid);
    let mut b = Node::start(&db, &nb);
    b.connected_to(a.id());
    assert!(clips(&mut b).is_empty());
    a.copy("after the change");
    b.receive("after the change");
}

#[test]
fn asking_take_discard_and_replace() {
    let (_root, d) = dirs(3);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    let mut c = Node::start(&d[2], "c");
    pair(&mut a, &mut b);
    pair(&mut b, &mut c);
    let aid = a.id();
    set_modes(&b, aid, SendMode::Auto, RecvMode::Ask);

    a.copy("first");
    let first = waiting(&mut b, "first");
    assert_eq!((first.from, first.id.origin), (aid, aid));
    assert!(!first.sensitive && first.arrived_unix > 0 && first.image().is_none());
    assert!(!format!("{first:?}").contains("first"));
    assert_eq!(b.core.waiting_clips(), std::slice::from_ref(&first));

    // Replaced, by something too large to come inline.
    let large = "x".repeat(50_000);
    a.copy(&large);
    let second = waiting(&mut b, &large);
    assert_eq!(b.core.take_clip(first.id), Err(CoreError::UnknownClip));
    assert_eq!(b.core.discard_clip(first.id), Err(CoreError::UnknownClip));
    // A says it arrived.
    a.wait(|e| match e {
        Ev::Diag(DiagnosticEvent::Sync(nibble_sync::Event::AckReceived { id, status, .. })) => {
            let applied = *status == nibble_proto::v1::AckStatus::Applied;
            (id.counter == second.id.counter && applied).then_some(())
        }
        _ => None,
    });
    assert!(clips(&mut b).is_empty());

    b.core.take_clip(second.id).unwrap();
    // A second press finds nothing, now or when its turn comes.
    let _ = b.core.take_clip(second.id);
    none_waiting(&mut b);
    let got = b.receive(&large);
    assert_eq!((got.id, got.from), (second.id, aid));
    assert!(clips(&mut b).is_empty());
    // Taken is not copied: nobody gets it.
    assert!(clips(&mut c).is_empty() && clips(&mut a).is_empty());

    a.copy("third");
    let third = waiting(&mut b, "third");
    b.core.discard_clip(third.id).unwrap();
    none_waiting(&mut b);
    assert_eq!(b.core.take_clip(third.id), Err(CoreError::UnknownClip));
    assert!(clips(&mut b).is_empty());

    // What the user does not want any more at all.
    let fill = |a: &Node, b: &mut Node, text: &str| {
        a.copy(text);
        waiting(b, text);
    };
    fill(&a, &mut b, "paused");
    b.core.discard_waiting_clips();
    none_waiting(&mut b);
    fill(&a, &mut b, "never");
    set_modes(&b, aid, SendMode::Auto, RecvMode::Never);
    none_waiting(&mut b);
    set_modes(&b, aid, SendMode::Auto, RecvMode::Ask);
    // Once A knows that B accepts items again.
    let end = Instant::now() + WAIT;
    while b.core.waiting_clips().is_empty() {
        assert!(Instant::now() < end);
        a.copy("restart");
        std::thread::sleep(Duration::from_millis(200));
    }
    // Android does this when the Wi-Fi changes: what waits stays, and can still be taken.
    b.core.stop();
    b.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    b.run();
    b.connected_to(aid);
    let kept = b.core.waiting_clips();
    assert_eq!(kept.len(), 1);
    forget(&mut b);
    b.core.take_clip(kept[0].id).unwrap();
    b.receive("restart");
    none_waiting(&mut b);
    a.copy("unpair");
    waiting(&mut b, "unpair");
    b.core.unpair(&aid).unwrap();
    none_waiting(&mut b);
    assert!(clips(&mut b).is_empty());
}

/// A password that nobody takes goes by itself; a taken one is cleared after its time.
#[test]
fn a_waiting_password_expires() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let (aid, bid) = (a.id(), b.id());
    let passwords = |send, recv| PeerGrants {
        send: SendMode::Manual,
        recv: RecvMode::Ask,
        send_sensitive: send,
        recv_sensitive: recv,
    };
    a.core
        .set_peer_grants(&bid, passwords(true, false))
        .unwrap();
    b.core
        .set_peer_grants(&aid, passwords(false, true))
        .unwrap();
    let send = |text: &str| {
        let clip = LocalClip {
            source: ClipSource::Manual,
            sensitivity: Sensitivity::Sensitive,
            ..LocalClip::text(text)
        };
        assert_eq!(a.core.submit_local_clip(clip), SubmitResult::Queued);
    };
    assert!(a.core.flush(WAIT) && b.core.flush(WAIT));
    // Until the capabilities have arrived it is not offered.
    let end = Instant::now() + WAIT;
    while b.core.waiting_clips().is_empty() {
        assert!(Instant::now() < end);
        send("password");
        std::thread::sleep(Duration::from_millis(200));
    }
    let list = b.core.waiting_clips();
    assert!(list[0].sensitive && !format!("{list:?}").contains("password"));
    let arrived = Instant::now();
    let gone = b.wait_for(Duration::from_secs(40), |e| {
        matches!(e, Ev::Waiting(l) if l.is_empty()).then_some(())
    });
    assert!(gone.is_some() && arrived.elapsed() > Duration::from_secs(25));
    assert_eq!(b.core.take_clip(list[0].id), Err(CoreError::UnknownClip));
    assert!(clips(&mut b).is_empty());

    forget(&mut b);
    send("password");
    let w = waiting(&mut b, "password");
    b.core.take_clip(w.id).unwrap();
    let c = b.receive("password");
    assert!(c.sensitive && c.ttl_seconds == 30);

    // Nothing would end its time while the core is stopped.
    forget(&mut b);
    send("another password");
    waiting(&mut b, "another password");
    b.core.stop();
    none_waiting(&mut b);
}

// ----- where to sync (03 §3.4a) -----

/// A port that is free for UDP and TCP right now.
fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn nothing_bound(port: u16) -> bool {
    std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok()
        && std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
}

fn silent(n: &mut Node) {
    n.wait(|e| matches!(e, Ev::Status(CoreStatus::Silent)).then_some(()));
    assert!(n.core.is_running() && n.core.is_silent());
    assert_eq!(n.core.diagnostics().local_addr, None);
}

fn started(n: &mut Node) {
    n.wait(|e| matches!(e, Ev::Status(CoreStatus::Started { .. })).then_some(()));
    assert!(!n.core.is_silent());
}

fn offline(n: &mut Node, peer: DeviceId) {
    let deadline = Instant::now() + WAIT;
    while n.core.peer(&peer).unwrap().state == PeerState::Connected {
        assert!(Instant::now() < deadline, "{}: still connected", n.name);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Drop the status events seen so far, so the next wait sees a new one.
fn forget(n: &mut Node) {
    while n.rx.try_recv().is_ok() {}
    n.backlog.clear();
}

/// A silent core has no UDP and no TCP port, also not after being open, and stops and
/// starts while silent.
#[test]
fn silent_binds_nothing() {
    let (_root, d) = dirs(1);
    let port = free_port();
    let cfg = CoreConfig {
        port: Some(port),
        listen_policy: ListenPolicy::Silent,
        ..config(&d[0], "a")
    };
    let mut a = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
    a.core.start();
    silent(&mut a);
    assert!(nothing_bound(port));

    a.core.set_listen_policy(ListenPolicy::Open);
    started(&mut a);
    assert!(std::net::UdpSocket::bind(("127.0.0.1", port)).is_err());
    std::net::TcpStream::connect(("127.0.0.1", port)).expect("TCP listens");

    a.core.set_listen_policy(ListenPolicy::Silent);
    silent(&mut a);
    assert!(nothing_bound(port));

    // Closed and opened again at once: the same port.
    forget(&mut a);
    for _ in 0..5 {
        a.core.set_listen_policy(ListenPolicy::Open);
        a.core.set_listen_policy(ListenPolicy::Silent);
    }
    a.core.set_listen_policy(ListenPolicy::Open);
    a.core.flush(Duration::from_secs(10));
    assert_eq!(a.core.diagnostics().local_addr.unwrap().port(), port);
    forget(&mut a);
    a.core.set_listen_policy(ListenPolicy::Silent);
    silent(&mut a);

    a.core.stop();
    a.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    assert!(!a.core.is_running() && !a.core.is_silent());
    a.core.start();
    silent(&mut a);

    // Quick changes, ending open and then stopped, leave nothing behind.
    for _ in 0..3 {
        a.core.set_listen_policy(ListenPolicy::Open);
        a.core.set_listen_policy(ListenPolicy::OpenWhenSeen);
        a.core.stop();
        a.core.start();
        a.core.set_listen_policy(ListenPolicy::Silent);
    }
    a.core.stop();
    a.core.flush(Duration::from_secs(5));
    assert!(!a.core.is_running());
    assert!(nothing_bound(port));
}

/// Becoming silent ends the sessions; cached and manual addresses are not dialed; what was
/// copied meanwhile arrives when the device is open again.
#[test]
fn silent_ends_sessions_dials_nothing_and_delivers_later() {
    let (_root, d) = dirs(2);
    let mut a = Node::start(&d[0], "a");
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    let (aid, bid) = (a.id(), b.id());

    forget(&mut b);
    b.core.set_listen_policy(ListenPolicy::Silent);
    silent(&mut b);
    offline(&mut a, bid);
    offline(&mut b, aid);
    // `a` off the network too, so that it is `b` that has to dial.
    forget(&mut a);
    a.core.set_listen_policy(ListenPolicy::Silent);
    silent(&mut a);

    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = udp.local_addr().unwrap();
    let tcp = std::net::TcpListener::bind(addr).unwrap();
    udp.set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    tcp.set_nonblocking(true).unwrap();
    b.core.add_manual_address(None, &addr.to_string()).unwrap();
    b.copy("from b while silent");
    let mut buf = [0; 2048];
    assert!(udp.recv_from(&mut buf).is_err(), "a silent core dialed");
    assert!(tcp.accept().is_err(), "a silent core dialed over TCP");

    b.core.set_listen_policy(ListenPolicy::Open);
    started(&mut b);
    udp.set_read_timeout(Some(WAIT)).unwrap();
    udp.recv_from(&mut buf)
        .expect("open again, it dials the manual address");
    a.core.set_listen_policy(ListenPolicy::Open);
    a.receive("from b while silent");

    // The other way round.
    forget(&mut b);
    b.core.set_listen_policy(ListenPolicy::Silent);
    silent(&mut b);
    offline(&mut a, bid);
    a.copy("from a while b is silent");
    b.core.set_listen_policy(ListenPolicy::Open);
    b.receive("from a while b is silent");
}

/// Two silent devices pair: both are on the network for that and silent again afterwards.
/// A cancelled window, and a policy change in mid-pairing, end the same way.
#[test]
fn pairing_opens_a_silent_device_until_it_ends() {
    let (_root, d) = dirs(2);
    let mut nodes = Vec::new();
    for (dir, name) in d.iter().zip(["a", "b"]) {
        let cfg = CoreConfig {
            listen_policy: ListenPolicy::Silent,
            ..config(dir, name)
        };
        let mut n = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
        n.core.start();
        silent(&mut n);
        nodes.push(n);
    }
    let mut b = nodes.pop().unwrap();
    let mut a = nodes.pop().unwrap();

    // Cancelled.
    a.core.open_pairing_window().unwrap();
    started(&mut a);
    a.wait(|e| matches!(e, Ev::Pairing(PairingUpdate::WindowOpened { .. })).then_some(()));
    // A policy change in mid-pairing does not end it.
    a.core.set_listen_policy(ListenPolicy::Open);
    a.core.set_listen_policy(ListenPolicy::Silent);
    a.core.flush(Duration::from_secs(5));
    assert!(!a.core.is_silent());
    forget(&mut a);
    a.core.cancel_pairing();
    silent(&mut a);
    forget(&mut b);

    pair(&mut a, &mut b);
    silent(&mut a);
    silent(&mut b);
    let (aid, bid) = (a.id(), b.id());
    offline(&mut a, bid);
    offline(&mut b, aid);
}

fn shown_code(n: &mut Node, renewed: bool) -> String {
    n.wait(|e| match e {
        Ev::Pairing(PairingUpdate::Code {
            code,
            expires_in,
            renewed: r,
            addrs,
        }) if *r == renewed => {
            assert!(!addrs.is_empty());
            assert!(*expires_in > Duration::ZERO);
            Some(code.to_display().to_string())
        }
        _ => None,
    })
}

/// Pairing with a code between two silent devices: `a` announces itself only while it shows
/// the code, `b` lists it (without a socket) only while its user looks.
#[test]
fn silent_devices_find_each_other_and_pair_with_a_code() {
    let (_root, d) = dirs(2);
    let hooks = [Arc::new(Hooks::default()), Arc::new(Hooks::default())];
    let mut nodes = Vec::new();
    for ((dir, name), h) in d.iter().zip(["a", "b"]).zip(&hooks) {
        let cfg = CoreConfig {
            listen_policy: ListenPolicy::Silent,
            discovery: DiscoveryMode::External,
            ..config(dir, name)
        };
        let mut n = Node::open_with(cfg, h.clone()).unwrap();
        assert_eq!(n.core.open_pairing_code(), Err(CoreError::NotRunning));
        n.core.start();
        silent(&mut n);
        nodes.push(n);
    }
    let mut b = nodes.pop().unwrap();
    let mut a = nodes.pop().unwrap();
    let [ah, bh] = hooks;

    b.core.set_pairing_browsing(true).unwrap();
    settles("b looks", || {
        *bh.pairing_browsing.lock().unwrap() == Some(true)
    });
    assert!(b.core.is_silent(), "looking opens no socket");
    assert_eq!(
        *bh.browsing.lock().unwrap(),
        None,
        "nor asks for paired ones"
    );

    a.core.open_pairing_code().unwrap();
    let code = shown_code(&mut a, false);
    let last = |h: &Hooks| h.pairing_adverts.lock().unwrap().last().cloned().flatten();
    settles("a announces", || last(&ah).is_some());
    let ad = last(&ah).unwrap();
    assert_eq!((ad.name.as_str(), ad.kind.as_str()), ("a", "desktop"));
    let addr = a.core.diagnostics().local_addr.unwrap();
    assert_eq!(ad.port, addr.port());

    let resolved = |name: &str| PlatformDiscoveryEvent::PairingResolved {
        instance: ad.instance.to_string(),
        txt: vec![
            ("v".into(), b"2".to_vec()),
            ("n".into(), name.into()),
            ("k".into(), ad.kind.clone().into()),
        ],
        // Loopback addresses are dropped from discovery.
        addrs: vec![([192, 168, 77, 1], ad.port).into()],
    };
    b.core.on_discovery(resolved("a"));
    b.core.on_discovery(resolved("a"));
    let found = |n: &mut Node| {
        n.wait(|e| match e {
            Ev::Pairing(PairingUpdate::DeviceFound(d)) => Some(d.clone()),
            _ => None,
        })
    };
    let dev = found(&mut b);
    assert_eq!((dev.name.as_str(), dev.instance), ("a", ad.instance));
    b.core.on_discovery(resolved("a2"));
    assert_eq!(found(&mut b).name, "a2", "the unchanged one was not told");
    // Its own announcement is not on a's list.
    a.core.set_pairing_browsing(true).unwrap();
    a.core.on_discovery(resolved("a"));
    a.core.flush(WAIT);
    a.core.set_pairing_browsing(false).unwrap();
    let mine = a.wait_for(Duration::from_millis(100), |e| {
        matches!(e, Ev::Pairing(PairingUpdate::DeviceFound(_))).then_some(())
    });
    assert!(mine.is_none());

    assert_eq!(
        b.core.pair_from_code("1234 567", vec![addr]),
        Err(CoreError::InvalidCode)
    );
    let handle = b.core.pair_from_code(&code, vec![addr]).unwrap();
    let info = b.wait(|e| match e {
        Ev::Pairing(PairingUpdate::Initiator {
            handle: h,
            event: InitiatorEvent::Finished(res),
        }) if *h == handle => Some(res.clone()),
        _ => None,
    });
    assert_eq!(info.expect("paired").peer.pk.device_id(), a.id());
    settles("a withdraws it", || last(&ah).is_none());
    b.core.set_pairing_browsing(false).unwrap();
    settles("b stops looking", || {
        *bh.pairing_browsing.lock().unwrap() == Some(false)
    });
    forget(&mut a);
    forget(&mut b);
    a.core.flush(WAIT);
    settles("both silent", || a.core.is_silent() && b.core.is_silent());
    assert_eq!(a.core.peers().len(), 1);

    // A link needs no announcement, and each code window has a new instance name.
    let n = ah.pairing_adverts.lock().unwrap().iter().flatten().count();
    a.core.open_pairing_window().unwrap();
    a.wait(|e| matches!(e, Ev::Pairing(PairingUpdate::WindowOpened { .. })).then_some(()));
    a.core.flush(WAIT);
    assert_eq!(
        ah.pairing_adverts.lock().unwrap().iter().flatten().count(),
        n
    );
    a.core.open_pairing_code().unwrap();
    settles("announced again", || last(&ah).is_some());
    assert_ne!(last(&ah).unwrap().instance, ad.instance);
}

/// The lockout outlives the socket: a silent device closes it after every window.
#[test]
fn lockout_survives_going_silent() {
    let (_root, d) = dirs(2);
    let cfg = CoreConfig {
        listen_policy: ListenPolicy::Silent,
        ..config(&d[0], "a")
    };
    let mut a = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
    a.core.start();
    silent(&mut a);
    let mut b = Node::start(&d[1], "b");
    a.core.open_pairing_code().unwrap();
    for n in 0..3 {
        let code = shown_code(&mut a, n > 0);
        let wrong = if code == "0000 0000" {
            "00000001"
        } else {
            "00000000"
        };
        let addr = a.core.diagnostics().local_addr.unwrap();
        let handle = b.core.pair_from_code(wrong, vec![addr]).unwrap();
        let r = b.wait(|e| match e {
            Ev::Pairing(PairingUpdate::Initiator {
                handle: h,
                event: InitiatorEvent::Finished(res),
            }) if *h == handle => Some(res.clone()),
            _ => None,
        });
        assert_eq!(r.unwrap_err(), PairFailure::WrongCode);
    }
    forget(&mut a);
    settles("silent", || a.core.is_silent());
    a.core.open_pairing_code().unwrap();
    let retry = a.wait(|e| match e {
        Ev::Pairing(PairingUpdate::WindowFailed { retry_in, .. }) => Some(*retry_in),
        _ => None,
    });
    let retry = retry.expect("a lockout");
    assert!(retry > Duration::from_secs(5) && retry <= Duration::from_secs(30));
    assert!(a.core.peers().is_empty() && b.core.peers().is_empty());
}

/// An empty list of chosen interfaces is silent whatever the policy says; a restriction to the
/// interface at hand is not.
#[test]
fn chosen_interfaces_restrict() {
    struct Chosen(Mutex<Option<Vec<String>>>);
    impl PlatformHooks for Chosen {
        fn chosen_interfaces(&self) -> Option<Vec<String>> {
            self.0.lock().unwrap().clone()
        }
    }
    let (_root, d) = dirs(1);
    let hooks = Arc::new(Chosen(Mutex::new(Some(Vec::new()))));
    let mut a = Node::open_with(config(&d[0], "a"), hooks.clone()).unwrap();
    a.core.start();
    silent(&mut a);
    *hooks.0.lock().unwrap() = Some(vec!["wlan0".into()]);
    a.core.on_network(NetworkEvent::Changed);
    started(&mut a);
    forget(&mut a);
    *hooks.0.lock().unwrap() = Some(Vec::new());
    a.core.on_network(NetworkEvent::Changed);
    silent(&mut a);
}

/// A device on two networks that syncs on the chosen ones only.
struct TwoNetworks {
    hooks: Hooks,
    chosen: Mutex<Option<Vec<String>>>,
    interfaces: Vec<LocalInterface>,
}

impl TwoNetworks {
    fn new(interfaces: &[(&str, &str)]) -> Arc<Self> {
        let interface = |(name, ip): &(&str, &str)| LocalInterface {
            name: (*name).into(),
            ip: ip.parse().unwrap(),
            prefix_len: 24,
        };
        Arc::new(Self {
            hooks: Hooks::default(),
            chosen: Mutex::new(None),
            interfaces: interfaces.iter().map(interface).collect(),
        })
    }
}

impl PlatformHooks for TwoNetworks {
    fn set_discovery_advertisement(&self, instance: Option<AdvertisedInstance>) {
        self.hooks.set_discovery_advertisement(instance);
    }
    fn set_discovery_browsing(&self, on: bool) {
        self.hooks.set_discovery_browsing(on);
    }
    fn set_pairing_browsing(&self, on: bool) {
        self.hooks.set_pairing_browsing(on);
    }
    fn local_interfaces(&self) -> Option<Vec<LocalInterface>> {
        Some(self.interfaces.clone())
    }
    fn chosen_interfaces(&self) -> Option<Vec<String>> {
        self.chosen.lock().unwrap().clone()
    }
}

/// Nothing that opens, closes or connects.
fn no_change(n: &mut Node, wait: Duration) {
    let change = n.wait_for(wait, |e| match e {
        Ev::Status(s) => Some(format!("{s:?}")),
        Ev::Peer(p) => Some(format!("{p:?}")),
        _ => None,
    });
    assert_eq!(change, None);
}

/// SR4-01: looking for devices that show a code keeps the sessions, the port and the announcement
/// of a device that is open on chosen networks.
#[test]
fn looking_for_devices_does_not_open_other_networks() {
    let (_root, d) = dirs(2);
    let hooks = TwoNetworks::new(&[("wlan0", "192.168.77.20"), ("wlan1", "192.168.88.20")]);
    *hooks.chosen.lock().unwrap() = Some(vec!["wlan0".into()]);
    let cfg = CoreConfig {
        discovery: DiscoveryMode::External,
        ..config(&d[0], "a")
    };
    let mut a = Node::open_with(cfg, hooks.clone()).unwrap();
    a.run();
    let mut b = Node::start(&d[1], "b");
    pair(&mut a, &mut b);
    // The pairing lifted the restriction for a moment.
    let moment = Duration::from_secs(4);
    while a
        .wait_for(moment, |e| matches!(e, Ev::Status(_)).then_some(()))
        .is_some()
    {}
    a.connected_to(b.id());
    settled_sessions(&[&a, &b], 1);
    forget(&mut a);
    let adverts = hooks.hooks.adverts.lock().unwrap().len();

    for on in [true, false] {
        a.core.set_pairing_browsing(on).unwrap();
        settles("looking", || {
            *hooks.hooks.pairing_browsing.lock().unwrap() == Some(on)
        });
        no_change(&mut a, Duration::from_millis(700));
    }
    assert_eq!(hooks.hooks.adverts.lock().unwrap().len(), adverts);
    settled_sessions(&[&a, &b], 1);
}

/// The same with our own mDNS: the list shows a device on the network that was not chosen, and
/// nothing else comes of it, although that device is a paired one that announces itself there.
#[cfg(feature = "mdns")]
#[test]
#[ignore = "sends multicast: only inside a docker network, never on the host network"]
fn the_list_shows_devices_on_other_networks_and_nothing_more() {
    let (_root, d) = dirs(2);
    let out = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    out.connect("192.0.2.1:9").unwrap(); // sends nothing
    let here = out.local_addr().unwrap().ip().to_string();
    let hooks = TwoNetworks::new(&[("chosen0", "192.168.77.20"), ("eth0", &here)]);
    let node = |dir: &Path, name: &str, hooks: Arc<dyn PlatformHooks>| {
        let cfg = CoreConfig {
            bind: BindAddr::Wildcard,
            discovery: DiscoveryMode::Mdns {
                ipv6: false,
                only_interfaces: Vec::new(),
            },
            ..config(dir, name)
        };
        let mut n = Node::open_with(cfg, hooks).unwrap();
        n.run();
        n
    };
    let mut a = node(&d[0], "a", hooks.clone());
    let mut b = node(&d[1], "b", Arc::new(NoHooks));
    pair(&mut a, &mut b);
    std::thread::sleep(Duration::from_secs(4));
    forget(&mut a);
    *hooks.chosen.lock().unwrap() = Some(vec!["chosen0".into()]);
    a.core.on_network(NetworkEvent::Changed);
    started(&mut a);
    offline(&mut a, b.id());
    a.core.flush(WAIT);
    forget(&mut a);

    b.core.open_pairing_code().unwrap();
    shown_code(&mut b, false);
    no_change(&mut a, Duration::from_secs(1));
    a.core.set_pairing_browsing(true).unwrap();
    let found = a.wait(|e| match e {
        Ev::Pairing(PairingUpdate::DeviceFound(d)) => Some(d.clone()),
        _ => None,
    });
    assert_eq!(found.name, "b");
    no_change(&mut a, Duration::from_secs(5));
    b.core.cancel_pairing();
    a.wait(|e| matches!(e, Ev::Pairing(PairingUpdate::DeviceLost { .. })).then_some(()));
    a.core.set_pairing_browsing(false).unwrap();
    no_change(&mut a, Duration::from_secs(1));
    offline(&mut a, b.id());
}

/// The platform's side of a device that waits for a paired one.
#[derive(Default)]
struct Waiting {
    hooks: Hooks,
    wifi: Mutex<String>,
}

impl PlatformHooks for Waiting {
    fn set_discovery_advertisement(&self, instance: Option<AdvertisedInstance>) {
        self.hooks.set_discovery_advertisement(instance);
    }
    fn set_discovery_browsing(&self, on: bool) {
        self.hooks.set_discovery_browsing(on);
    }
    fn local_interfaces(&self) -> Option<Vec<LocalInterface>> {
        let ip = self.wifi.lock().unwrap().parse().unwrap();
        Some(vec![LocalInterface {
            name: "wlan0".into(),
            ip,
            prefix_len: 24,
        }])
    }
}

fn settles(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `OpenWhenSeen`: browsing and silent until a paired device's announcement, then open until
/// the network changes.
#[test]
fn opens_when_a_paired_device_is_seen_until_the_network_changes() {
    let (_root, d) = dirs(3);
    let a_hooks = Arc::new(Hooks::default());
    let b_hooks = Arc::new(Waiting {
        wifi: Mutex::new("192.168.77.20".into()),
        ..Waiting::default()
    });
    let node = |dir: &Path, name: &str, hooks: Arc<dyn PlatformHooks>| {
        let cfg = CoreConfig {
            discovery: DiscoveryMode::External,
            ..config(dir, name)
        };
        let mut n = Node::open_with(cfg, hooks).unwrap();
        n.run();
        n
    };
    let mut a = node(&d[0], "a", a_hooks.clone());
    let mut b = node(&d[1], "b", b_hooks.clone());
    let stranger_hooks = Arc::new(Hooks::default());
    let _stranger = node(&d[2], "stranger", stranger_hooks.clone());
    pair(&mut a, &mut b);
    let (aid, bid) = (a.id(), b.id());
    let advert = |h: &Hooks| h.adverts.lock().unwrap().last().cloned().flatten();
    let resolved = |h: &Hooks| {
        settles("an announcement", || advert(h).is_some());
        let ad = advert(h).unwrap();
        PlatformDiscoveryEvent::Resolved {
            instance: ad.instance.to_string(),
            // Loopback addresses are dropped from discovery; this one is on b's Wi-Fi.
            addrs: vec![([192, 168, 77, 1], ad.port).into()],
        }
    };
    let quiet = |b: &mut Node| {
        silent(b);
        settles("no announcement", || advert(&b_hooks.hooks).is_none());
        settles("browsing", || {
            *b_hooks.hooks.browsing.lock().unwrap() == Some(true)
        });
        assert_eq!(b.core.diagnostics().discovery_backend, "external");
    };

    forget(&mut b);
    b.core.set_listen_policy(ListenPolicy::OpenWhenSeen);
    quiet(&mut b);
    offline(&mut a, bid);

    // A stranger's announcement changes nothing.
    b.core.on_discovery(resolved(&stranger_hooks));
    b.core.flush(Duration::from_secs(5));
    assert!(b.core.is_silent());

    b.core.on_discovery(resolved(&a_hooks));
    started(&mut b);
    a.connected_to(bid);
    b.connected_to(aid);
    settles("announces", || advert(&b_hooks.hooks).is_some());

    // Neither a renewed lease nor the same policy again is a new network.
    forget(&mut b);
    *b_hooks.wifi.lock().unwrap() = "192.168.77.99".into();
    b.core.on_network(NetworkEvent::Changed);
    b.core.set_listen_policy(ListenPolicy::OpenWhenSeen);
    b.core.flush(Duration::from_secs(5));
    assert!(!b.core.is_silent());

    // Another prefix is.
    *b_hooks.wifi.lock().unwrap() = "192.168.78.20".into();
    b.core.on_network(NetworkEvent::Changed);
    quiet(&mut b);
    offline(&mut a, bid);

    // The same prefix, but the platform knows it is another network.
    b.core.on_discovery(resolved(&a_hooks));
    started(&mut b);
    forget(&mut b);
    b.core.on_network(NetworkEvent::Moved);
    quiet(&mut b);

    // A change nobody reports is noticed too.
    b.core.on_discovery(resolved(&a_hooks));
    started(&mut b);
    forget(&mut b);
    *b_hooks.wifi.lock().unwrap() = "192.168.79.20".into();
    silent(&mut b);
}

/// A rebind while silent sets the address of the next bind.
#[test]
fn rebind_while_silent() {
    let (_root, d) = dirs(1);
    let cfg = CoreConfig {
        listen_policy: ListenPolicy::Silent,
        ..config(&d[0], "a")
    };
    let mut a = Node::open_with(cfg, Arc::new(NoHooks)).unwrap();
    a.core.start();
    silent(&mut a);
    a.core.on_network(NetworkEvent::Rebind {
        addr: "127.0.0.2".parse().unwrap(),
    });
    a.core.set_listen_policy(ListenPolicy::Open);
    started(&mut a);
    assert_eq!(
        a.core.diagnostics().local_addr.unwrap().ip(),
        "127.0.0.2".parse::<std::net::IpAddr>().unwrap()
    );
}

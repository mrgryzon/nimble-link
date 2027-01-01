// SPDX-License-Identifier: GPL-3.0-or-later
//! The FFI surface driven from Rust, with Rust implementations of the app's callbacks: pairing
//! and sync over 127.0.0.1, and callbacks that fail or panic.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nibble_ffi::*;

const WAIT: Duration = Duration::from_secs(15);

/// How a callback misbehaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    No,
    Error,
    Panic,
}

impl Fail {
    fn check(self) -> Result<(), CallbackError> {
        match self {
            Fail::No => Ok(()),
            Fail::Error => Err(CallbackError::Failed),
            Fail::Panic => panic!("callback panic (expected by this test)"),
        }
    }
}

#[derive(Default)]
struct Memory(Mutex<HashMap<String, Vec<u8>>>);

struct Store {
    values: Arc<Memory>,
    load: Fail,
    store: Fail,
}

impl SecretStore for Store {
    fn load(&self, key: String) -> Result<Option<Vec<u8>>, CallbackError> {
        self.load.check()?;
        Ok(self.values.0.lock().unwrap().get(&key).cloned())
    }
    fn store(&self, key: String, value: Vec<u8>) -> Result<(), CallbackError> {
        self.store.check()?;
        self.values.0.lock().unwrap().insert(key, value);
        Ok(())
    }
    fn delete(&self, key: String) -> Result<(), CallbackError> {
        self.values.0.lock().unwrap().remove(&key);
        Ok(())
    }
}

struct Hooks {
    bind: Option<Fail>,
    rest: Fail,
}

const NO_HOOKS: Hooks = Hooks {
    bind: None,
    rest: Fail::No,
};

impl PlatformHooks for Hooks {
    fn wants_bind_socket(&self) -> Result<bool, CallbackError> {
        Ok(self.bind.is_some())
    }
    fn bind_socket(&self, _fd: i32) -> Result<bool, CallbackError> {
        self.bind.unwrap_or(Fail::No).check()?;
        Ok(true)
    }
    fn set_discovery_advertisement(
        &self,
        _instance: Option<AdvertisedInstance>,
    ) -> Result<(), CallbackError> {
        self.rest.check()
    }
    fn set_discovery_browsing(&self, _on: bool) -> Result<(), CallbackError> {
        self.rest.check()
    }
    fn set_pairing_advertisement(
        &self,
        _advertisement: Option<PairingAdvertisement>,
    ) -> Result<(), CallbackError> {
        self.rest.check()
    }
    fn set_pairing_browsing(&self, _on: bool) -> Result<(), CallbackError> {
        self.rest.check()
    }
    fn local_interfaces(&self) -> Result<Option<Vec<LocalInterface>>, CallbackError> {
        self.rest.check()?;
        Ok(None)
    }
}

#[derive(Debug)]
enum Ev {
    Status(CoreStatus),
    Clip(RemoteClip),
    Waiting(Vec<WaitingClip>),
    Peer(PeerInfo),
    Removed(String, RemovalReason),
    Pairing(PairingUpdate),
    Log(LogLevel, String),
    Diag(DiagnosticEvent),
    Files(FileEvent),
    Browsed(u64, BrowseResult),
}

struct Recorder {
    tx: Mutex<mpsc::Sender<Ev>>,
    fail: Fail,
    /// Also fail `on_status` and `on_log` (else the test could not see that the core runs).
    fail_all: AtomicBool,
}

impl Recorder {
    fn send(&self, e: Ev) -> Result<(), CallbackError> {
        let _ = self.tx.lock().unwrap().send(e);
        Ok(())
    }
}

impl CoreListener for Recorder {
    fn on_status(&self, status: CoreStatus) -> Result<(), CallbackError> {
        self.send(Ev::Status(status))?;
        if self.fail_all.load(Ordering::Relaxed) {
            self.fail.check()?;
        }
        Ok(())
    }
    fn on_remote_clip(&self, clip: RemoteClip) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Clip(clip))
    }
    fn on_clear_clip(&self, _clear: Arc<ClearClip>) -> Result<(), CallbackError> {
        self.fail.check()
    }
    fn on_waiting_clips(&self, clips: Vec<WaitingClip>) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Waiting(clips))
    }
    fn on_peer_state(&self, peer: PeerInfo) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Peer(peer))
    }
    fn on_peer_removed(
        &self,
        device_id: String,
        reason: RemovalReason,
    ) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Removed(device_id, reason))
    }
    fn on_pairing(&self, update: PairingUpdate) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Pairing(update))
    }
    fn on_log(&self, level: LogLevel, message: String) -> Result<(), CallbackError> {
        if self.fail_all.load(Ordering::Relaxed) {
            self.fail.check()?;
        }
        self.send(Ev::Log(level, message))
    }
    fn on_diagnostic(&self, event: DiagnosticEvent) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Diag(event))
    }
    fn on_files(&self, event: FileEvent) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Files(event))
    }
    fn on_browsed(&self, id: u64, result: BrowseResult) -> Result<(), CallbackError> {
        self.fail.check()?;
        self.send(Ev::Browsed(id, result))
    }
}

struct Node {
    core: Arc<NibbleCore>,
    rx: mpsc::Receiver<Ev>,
    backlog: VecDeque<Ev>,
}

fn config(dir: &Path, name: &str) -> NibbleConfig {
    NibbleConfig {
        data_dir: dir.to_str().unwrap().into(),
        name: Some(name.into()),
        kind: DeviceKind::Phone,
        bind_address: Some("127.0.0.1".into()),
        loopback_dev: true,
        log_level: LogLevel::Info,
        listen_policy: None,
    }
}

fn open(
    dir: &Path,
    name: &str,
    values: Arc<Memory>,
    hooks: Hooks,
    listener: Fail,
    fail_all: bool,
) -> Result<Node, FfiError> {
    let (tx, rx) = mpsc::channel();
    let core = NibbleCore::new(
        config(dir, name),
        Arc::new(Store {
            values,
            load: Fail::No,
            store: Fail::No,
        }),
        Arc::new(hooks),
        Arc::new(Recorder {
            tx: Mutex::new(tx),
            fail: listener,
            fail_all: AtomicBool::new(fail_all),
        }),
        None,
        None,
    )?;
    Ok(Node {
        core,
        rx,
        backlog: VecDeque::new(),
    })
}

impl Node {
    fn start(dir: &Path, name: &str) -> Node {
        let mut n = open(dir, name, Arc::default(), NO_HOOKS, Fail::No, false).unwrap();
        n.run();
        n
    }

    fn run(&mut self) {
        self.core.start();
        self.wait(|e| matches!(e, Ev::Status(CoreStatus::Started { .. })).then_some(()));
    }

    fn wait<T>(&mut self, mut f: impl FnMut(&Ev) -> Option<T>) -> T {
        if let Some(i) = self.backlog.iter().position(|e| f(e).is_some()) {
            return f(&self.backlog.remove(i).unwrap()).unwrap();
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let e = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no matching event; got {:#?}", self.backlog));
            if let Some(t) = f(&e) {
                return t;
            }
            self.backlog.push_back(e);
        }
    }

    fn id(&self) -> String {
        self.core.identity().device_id
    }

    fn connected_to(&mut self, peer: &str) {
        let is_up = |p: &PeerInfo| p.id == peer && p.state == PeerState::Connected;
        if self.core.peers().iter().any(is_up) {
            return;
        }
        self.wait(|e| match e {
            Ev::Peer(p) if is_up(p) => Some(()),
            _ => None,
        });
    }

    fn copy(&self, text: &str) {
        self.submit(Content::Text { text: text.into() });
    }

    fn submit(&self, content: Content) {
        let r = self.core.submit_local_clip(LocalClip {
            content,
            sensitivity: Sensitivity::Normal,
            source: ClipSource::Manual,
            own_write: false,
            excluded_from_remote: false,
        });
        assert_eq!(r, SubmitResult::Queued);
    }

    fn clip(&mut self) -> RemoteClip {
        self.wait(|e| match e {
            Ev::Clip(c) => Some(c.clone()),
            _ => None,
        })
    }
}

fn text(clip: &RemoteClip) -> &str {
    match &clip.content {
        Content::Text { text } => text,
        Content::Image { .. } => panic!("an image"),
    }
}

fn link(r: &mut Node) -> String {
    r.core.open_pairing_window().unwrap();
    r.wait(|e| match e {
        Ev::Pairing(u @ PairingUpdate::WindowOpened { uri, .. }) => {
            assert!(!format!("{u:?}").contains(uri.as_str()));
            Some(uri.clone())
        }
        _ => None,
    })
}

#[test]
fn two_cores_pair_and_sync_both_ways() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Node::start(da.path(), "a");
    let mut b = Node::start(db.path(), "b");
    let uri = link(&mut a);
    let handle = b.core.pair_from_uri(uri).unwrap();
    let info = b.wait(|e| match e {
        Ev::Pairing(PairingUpdate::InitiatorSucceeded { handle: h, info }) if *h == handle => {
            Some(info.clone())
        }
        _ => None,
    });
    assert_eq!(info.device_id, a.id());
    assert!(info.peer_confirmed);
    a.wait(|e| matches!(e, Ev::Pairing(PairingUpdate::Paired { .. })).then_some(()));
    let (ida, idb) = (a.id(), b.id());
    a.connected_to(&idb);
    b.connected_to(&ida);
    b.wait(|e| matches!(e, Ev::Diag(DiagnosticEvent::SessionUp { .. })).then_some(()));

    a.copy("from a");
    let got = b.clip();
    assert_eq!((text(&got), got.from.as_str()), ("from a", &*ida));
    assert!(!format!("{got:?}").contains("from a"));
    // The same text again: written again, because Android's core cannot know whether the
    // clipboard still holds it.
    a.copy("from a");
    assert_eq!(text(&b.clip()), "from a");
    b.wait(|e| matches!(e, Ev::Log(..)).then_some(()));
    b.copy("from b");
    assert_eq!(text(&a.clip()), "from b");
    // Far too large to go inline: it is pulled.
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.resize(3 << 20, 7);
    let image = Content::Image {
        format: ImageFormat::Png,
        data,
    };
    a.submit(image.clone());
    assert!(b.clip().content == image, "another image arrived");

    let d = a.core.diagnostics();
    assert!(d.running && d.local_address.is_some());
    assert_eq!(d.sessions.len(), 1);
    assert_eq!(d.sessions[0].via, nibble_ffi::Via::Udp);
    assert!(d.tcp_listening);
    assert_eq!(d.discovery_backend, "external");

    a.core
        .set_peer_grants(
            idb.clone(),
            PeerGrants {
                send: SendMode::Never,
                receive: ReceiveMode::Auto,
                send_sensitive: false,
                receive_sensitive: false,
            },
        )
        .unwrap();
    a.wait(|e| matches!(e, Ev::Peer(p) if p.grants.send == SendMode::Never).then_some(()));

    a.core.unpair(idb.clone()).unwrap();
    a.wait(|e| matches!(e, Ev::Removed(id, RemovalReason::Local) if *id == idb).then_some(()));
    b.wait(|e| matches!(e, Ev::Removed(id, RemovalReason::ByPeer) if *id == ida).then_some(()));
    assert!(a.core.peers().is_empty());

    a.core.stop();
    a.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
}

/// The device asks: items wait, without the bytes of an image or the text of a password, until
/// they are taken or discarded.
#[test]
fn clips_wait_until_they_are_taken() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Node::start(da.path(), "a");
    let mut b = Node::start(db.path(), "b");
    let uri = link(&mut a);
    b.core.pair_from_uri(uri).unwrap();
    let (ida, idb) = (a.id(), b.id());
    a.connected_to(&idb);
    b.connected_to(&ida);
    b.core
        .change_peer_grants(
            ida.clone(),
            PeerGrantsChange {
                receive: Some(ReceiveMode::Ask),
                receive_sensitive: Some(true),
                ..PeerGrantsChange::default()
            },
        )
        .unwrap();
    b.wait(|e| matches!(e, Ev::Peer(p) if p.grants.receive == ReceiveMode::Ask && p.grants.receive_sensitive).then_some(()));
    a.core
        .change_peer_grants(
            idb,
            PeerGrantsChange {
                send: Some(SendMode::Manual),
                send_sensitive: Some(true),
                ..PeerGrantsChange::default()
            },
        )
        .unwrap();
    a.wait(|e| {
        matches!(e, Ev::Peer(p) if p.grants.send == SendMode::Manual && p.grants.send_sensitive)
            .then_some(())
    });
    let one = |b: &mut Node| {
        b.wait(|e| match e {
            Ev::Waiting(l) if l.len() == 1 => Some(l[0].clone()),
            _ => None,
        })
    };
    let none = |b: &mut Node| b.wait(|e| matches!(e, Ev::Waiting(l) if l.is_empty()).then_some(()));

    a.copy("for later");
    let w = one(&mut b);
    assert_eq!(
        (w.text.as_deref(), w.from.as_str()),
        (Some("for later"), &*ida)
    );
    assert_eq!((w.size, w.image, w.sensitive), (9, None, false));
    assert!(!format!("{w:?}").contains("for later"));
    assert_eq!(b.core.waiting_clips(), std::slice::from_ref(&w));
    assert_eq!(b.core.waiting_image(w.id.clone()), None);
    b.core.take_clip(w.id.clone()).unwrap();
    assert_eq!(text(&b.clip()), "for later");
    none(&mut b);
    assert_eq!(b.core.take_clip(w.id), Err(FfiError::UnknownClip));

    let data = b"\x89PNG\r\n\x1a\n picture".to_vec();
    a.submit(Content::Image {
        format: ImageFormat::Png,
        data: data.clone(),
    });
    let w = one(&mut b);
    assert_eq!((&w.text, w.image), (&None, Some(ImageFormat::Png)));
    assert_eq!(b.core.waiting_image(w.id.clone()), Some(data));
    b.core.discard_clip(w.id.clone()).unwrap();
    none(&mut b);
    assert_eq!(b.core.discard_clip(w.id), Err(FfiError::UnknownClip));

    let r = a.core.submit_local_clip(LocalClip {
        content: Content::Text {
            text: "hunter2".into(),
        },
        sensitivity: Sensitivity::Sensitive,
        source: ClipSource::Manual,
        own_write: false,
        excluded_from_remote: false,
    });
    assert_eq!(r, SubmitResult::Queued);
    let w = one(&mut b);
    assert_eq!((w.text, w.size, w.sensitive), (None, 7, true));
    b.core.discard_waiting_clips();
    none(&mut b);

    let bad = ItemId {
        origin: "x".into(),
        counter: 1,
    };
    assert_eq!(b.core.take_clip(bad), Err(FfiError::InvalidDeviceId));
}

#[test]
fn bad_arguments_are_typed_errors() {
    let d = tempfile::tempdir().unwrap();
    let a = Node::start(d.path(), "a");
    for bad in ["", "nonsense", "é"] {
        assert_eq!(a.core.unpair(bad.into()), Err(FfiError::InvalidDeviceId));
        assert_eq!(
            a.core
                .add_manual_address(Some(bad.into()), "192.168.1.2:1".into()),
            Err(FfiError::InvalidDeviceId)
        );
    }
    let secret = "nibble://pair?secret-part";
    let err = a.core.pair_from_uri(secret.into()).unwrap_err();
    assert!(matches!(err, FfiError::InvalidLink { .. }));
    assert!(!format!("{err} {err:?}").contains("secret-part"));
    assert_eq!(
        a.core.on_network(NetworkEvent::Rebind { addr: "x".into() }),
        Err(FfiError::InvalidAddress)
    );
    let mut s = a.core.settings();
    s.extra_local_prefixes = vec!["x".into()];
    assert!(matches!(
        a.core.set_settings(s),
        Err(FfiError::InvalidSetting { .. })
    ));
    assert_eq!(
        open(d.path(), "again", Arc::default(), NO_HOOKS, Fail::No, false).err(),
        Some(FfiError::DataDirInUse)
    );
}

#[test]
fn a_failing_secret_store_fails_closed() {
    for (load, store) in [
        (Fail::Error, Fail::No),
        (Fail::Panic, Fail::No),
        (Fail::No, Fail::Error),
        (Fail::No, Fail::Panic),
    ] {
        let d = tempfile::tempdir().unwrap();
        let values = Arc::new(Memory::default());
        let (tx, _rx) = mpsc::channel();
        let r = NibbleCore::new(
            config(d.path(), "a"),
            Arc::new(Store {
                values: values.clone(),
                load,
                store,
            }),
            Arc::new(NO_HOOKS),
            Arc::new(Recorder {
                tx: Mutex::new(tx),
                fail: Fail::No,
                fail_all: AtomicBool::new(false),
            }),
            None,
            None,
        );
        assert!(
            matches!(r, Err(FfiError::Secrets { .. })),
            "{load:?} {store:?}: {r:?}"
        );
        assert!(values.0.lock().unwrap().is_empty());
    }
}

#[test]
fn a_failing_bind_hook_fails_the_start() {
    for fail in [Fail::Error, Fail::Panic] {
        let d = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            bind: Some(fail),
            rest: Fail::No,
        };
        let mut n = open(d.path(), "a", Arc::default(), hooks, Fail::No, false).unwrap();
        n.core.start();
        n.wait(|e| matches!(e, Ev::Status(CoreStatus::StartFailed { .. })).then_some(()));
        assert!(!n.core.is_running());
    }
}

#[test]
fn failing_discovery_and_interface_hooks_leave_the_core_running() {
    for fail in [Fail::Error, Fail::Panic] {
        let d = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            bind: None,
            rest: fail,
        };
        let mut n = open(d.path(), "a", Arc::default(), hooks, Fail::No, false).unwrap();
        n.run();
        n.wait(|e| {
            matches!(e, Ev::Log(LogLevel::Warn, m) if m.contains("local_interfaces")).then_some(())
        });
        n.core.stop();
        n.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    }
}

#[test]
fn a_failing_listener_loses_only_its_events() {
    for fail in [Fail::Error, Fail::Panic] {
        let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut a = Node::start(da.path(), "a");
        let mut b = open(db.path(), "b", Arc::default(), NO_HOOKS, fail, true).unwrap();
        b.run();
        let uri = link(&mut a);
        // Every one of b's pairing, peer, clip and diagnostic callbacks fails.
        b.core.pair_from_uri(uri).unwrap();
        let idb = b.id();
        a.connected_to(&idb);
        // One copy after the other: of two at once, the older one is rightly dropped.
        b.copy("to a");
        assert_eq!(text(&a.clip()), "to a");
        a.copy("lost on b");
        let deadline = Instant::now() + WAIT;
        while b.core.diagnostics().peers.iter().all(|p| p.applied == 0) {
            assert!(Instant::now() < deadline, "b never applied the clip");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The event thread is still there.
        b.core.stop();
        b.wait(|e| matches!(e, Ev::Status(CoreStatus::Stopped)).then_some(()));
    }
}

/// Opens a window with a code on `r`: the code and where to reach it.
fn code(r: &mut Node) -> (String, Vec<String>) {
    r.core.open_pairing_code().unwrap();
    shown_code(r)
}

fn shown_code(r: &mut Node) -> (String, Vec<String>) {
    r.wait(|e| match e {
        Ev::Pairing(
            u @ PairingUpdate::Code {
                code, addresses, ..
            },
        ) => {
            assert!(!format!("{u:?}").contains(code.as_str()));
            Some((code.clone(), addresses.clone()))
        }
        _ => None,
    })
}

#[test]
fn two_cores_pair_with_a_code() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut a = Node::start(da.path(), "a");
    let mut b = Node::start(db.path(), "b");
    let (code, addresses) = code(&mut a);
    assert_eq!(
        b.core.pair_from_code("1234".into(), addresses.clone()),
        Err(FfiError::InvalidCode)
    );
    assert_eq!(
        b.core.pair_from_code(code.clone(), vec!["a:1".into()]),
        Err(FfiError::InvalidAddress)
    );

    let mut wrong = code.clone().into_bytes();
    wrong[0] = b'0' + (wrong[0] - b'0' + 1) % 10;
    let wrong = String::from_utf8(wrong).unwrap();
    b.core.pair_from_code(wrong, addresses.clone()).unwrap();
    b.wait(|e| {
        matches!(
            e,
            Ev::Pairing(PairingUpdate::InitiatorFailed {
                reason: PairFailure::WrongCode,
                ..
            })
        )
        .then_some(())
    });
    let (renewed, _) = shown_code(&mut a);

    b.core.pair_from_code(renewed, addresses).unwrap();
    let ida = a.id();
    b.wait(|e| match e {
        Ev::Pairing(PairingUpdate::InitiatorSucceeded { info, .. }) => {
            (info.device_id == ida).then_some(())
        }
        _ => None,
    });
}

/// Files in memory, as the app's storage.
#[derive(Default)]
struct Disk {
    files: Mutex<HashMap<String, Vec<u8>>>,
    fail: Mutex<Option<Fail>>,
}

impl Disk {
    fn check(&self) -> Result<(), StorageError> {
        match *self.fail.lock().unwrap() {
            Some(Fail::Error) => Err(StorageError::Full),
            Some(Fail::Panic) => panic!("callback panic (expected by this test)"),
            _ => Ok(()),
        }
    }
}

struct DiskStorage(Arc<Disk>);
struct DiskFile(Arc<Disk>, Mutex<String>);

impl FileStorage for DiskStorage {
    fn default_folder(&self) -> Result<String, StorageError> {
        Ok("memory".into())
    }
    fn open_folder(&self, folder: String) -> Result<Arc<dyn FileFolder>, StorageError> {
        if folder != "memory" {
            return Err(StorageError::Missing);
        }
        Ok(Arc::new(DiskStorage(self.0.clone())))
    }
}

impl FileFolder for DiskStorage {
    fn create(&self, partial: String) -> Result<Arc<dyn PartialFile>, StorageError> {
        self.0.check()?;
        self.0
            .files
            .lock()
            .unwrap()
            .insert(partial.clone(), Vec::new());
        Ok(Arc::new(DiskFile(self.0.clone(), Mutex::new(partial))))
    }
    fn reopen(&self, partial: String) -> Result<Arc<dyn PartialFile>, StorageError> {
        if !self.0.files.lock().unwrap().contains_key(&partial) {
            return Err(StorageError::Missing);
        }
        Ok(Arc::new(DiskFile(self.0.clone(), Mutex::new(partial))))
    }
    fn delete(&self, partial: String) -> Result<(), StorageError> {
        self.0.files.lock().unwrap().remove(&partial);
        Ok(())
    }
    fn free_space(&self) -> Result<u64, StorageError> {
        Ok(u64::MAX)
    }
}

impl DiskFile {
    fn with<T>(&self, f: impl FnOnce(&mut Vec<u8>) -> T) -> Result<T, StorageError> {
        let name = self.1.lock().unwrap().clone();
        let mut files = self.0.files.lock().unwrap();
        files.get_mut(&name).map(f).ok_or(StorageError::Missing)
    }
}

impl PartialFile for DiskFile {
    fn size(&self) -> Result<u64, StorageError> {
        self.with(|d| d.len() as u64)
    }
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        self.with(|d| {
            let from = (offset as usize).min(d.len());
            d[from..d.len().min(from + max as usize)].to_vec()
        })
    }
    fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<(), StorageError> {
        self.with(|d| {
            d.truncate(offset as usize);
            d.extend_from_slice(&data);
        })
    }
    fn finish(&self, name: String) -> Result<String, StorageError> {
        let data = self.with(std::mem::take)?;
        let mut files = self.0.files.lock().unwrap();
        files.remove(&*self.1.lock().unwrap());
        let stored = (0..)
            .map(|n| stored_file_name(name.clone(), n, 255))
            .find(|n| !files.contains_key(n))
            .unwrap();
        files.insert(stored.clone(), data);
        Ok(stored)
    }
    fn release(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

#[derive(Clone)]
struct Bytes(Arc<Vec<u8>>, Fail);

impl FileSource for Bytes {
    fn open(&self) -> Result<Arc<dyn OpenFile>, StorageError> {
        match self.1 {
            Fail::No => Ok(Arc::new(self.clone())),
            Fail::Error => Err(StorageError::Denied),
            Fail::Panic => panic!("callback panic (expected by this test)"),
        }
    }
}

impl OpenFile for Bytes {
    fn info(&self) -> Result<FileInfo, StorageError> {
        Ok(FileInfo {
            name: ".a\\b.bin".into(),
            size: self.0.len() as u64,
            stamp: "1".into(),
        })
    }
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        // More than asked for: the adapter cuts it.
        let from = (offset as usize).min(self.0.len());
        Ok(self.0[from..self.0.len().min(from + max as usize + 1)].to_vec())
    }
    fn release(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

fn open_files(
    dir: &Path,
    name: &str,
    disk: &Arc<Disk>,
    folders: Option<Arc<dyn FolderSharing>>,
) -> Node {
    let (tx, rx) = mpsc::channel();
    let core = NibbleCore::new(
        config(dir, name),
        Arc::new(Store {
            values: Arc::default(),
            load: Fail::No,
            store: Fail::No,
        }),
        Arc::new(NO_HOOKS),
        Arc::new(Recorder {
            tx: Mutex::new(tx),
            fail: Fail::No,
            fail_all: AtomicBool::new(false),
        }),
        Some(Arc::new(DiskStorage(disk.clone()))),
        folders,
    )
    .unwrap();
    let mut n = Node {
        core,
        rx,
        backlog: VecDeque::new(),
    };
    n.run();
    n
}

fn ended(n: &mut Node, id: Option<u64>) -> (Vec<String>, Vec<FailedFile>) {
    n.wait(|e| match e {
        Ev::Files(FileEvent::Ended { transfer }) if id.is_none_or(|i| i == transfer.id) => {
            match &transfer.phase {
                FilePhase::Ended { saved, failed } => Some((saved.clone(), failed.clone())),
                _ => None,
            }
        }
        _ => None,
    })
}

#[test]
fn files_cross_and_failing_callbacks_end_them() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (disk_a, disk_b) = (Arc::<Disk>::default(), Arc::<Disk>::default());
    let mut a = open_files(da.path(), "a", &disk_a, None);
    let mut b = open_files(db.path(), "b", &disk_b, None);
    let uri = link(&mut a);
    b.core.pair_from_uri(uri).unwrap();
    let (ida, idb) = (a.id(), b.id());
    a.connected_to(&idb);
    b.connected_to(&ida);
    assert_eq!(b.core.file_folder().as_deref(), Some("memory"));
    assert!(matches!(
        b.core.set_file_folder(Some("elsewhere".into())),
        Err(FfiError::FileFolder { .. })
    ));

    let data: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
    let source = Bytes(Arc::new(data.clone()), Fail::No);
    let id = a
        .core
        .send_files(idb.clone(), vec![Arc::new(source.clone())])
        .unwrap();
    let (saved, failed) = ended(&mut b, None);
    assert_eq!((saved, failed), (vec!["_.a_b.bin".to_owned()], Vec::new()));
    assert_eq!(disk_b.files.lock().unwrap()["_.a_b.bin"], data);
    assert!(ended(&mut a, Some(id)).1.is_empty());

    // Asked first, and then a source and a storage that fail.
    b.core
        .change_peer_grants(
            ida.clone(),
            PeerGrantsChange {
                files: Some(FileAccess::Ask),
                ..PeerGrantsChange::default()
            },
        )
        .unwrap();
    b.wait(|e| matches!(e, Ev::Peer(p) if p.files == FileAccess::Ask).then_some(()));
    a.core
        .send_files(idb.clone(), vec![Arc::new(source.clone())])
        .unwrap();
    let asked = b.wait(|e| match e {
        Ev::Files(FileEvent::Asked { transfer }) => Some(transfer.clone()),
        _ => None,
    });
    assert!(!format!("{asked:?}").contains("bin"));
    assert_eq!(b.core.file_transfers().len(), 1);
    *disk_b.fail.lock().unwrap() = Some(Fail::Error);
    b.core.answer_files(asked.id, true);
    let failed = ended(&mut b, Some(asked.id)).1;
    assert_eq!(failed[0].reason, FileFailure::NoSpace);
    *disk_b.fail.lock().unwrap() = Some(Fail::Panic);
    a.core
        .send_files(idb.clone(), vec![Arc::new(source)])
        .unwrap();
    let asked = b.wait(|e| match e {
        Ev::Files(FileEvent::Asked { transfer }) => Some(transfer.clone()),
        _ => None,
    });
    b.core.answer_files(asked.id, true);
    assert_eq!(
        ended(&mut b, Some(asked.id)).1[0].reason,
        FileFailure::Storage
    );
    for fail in [Fail::Error, Fail::Panic] {
        let id = a
            .core
            .send_files(idb.clone(), vec![Arc::new(Bytes(Arc::default(), fail))])
            .unwrap();
        assert_eq!(ended(&mut a, Some(id)).1[0].reason, FileFailure::Unreadable);
    }
}

/// One shared folder "top" with one file `private.txt`.
#[derive(Default)]
struct Tree {
    fail: Mutex<Option<Fail>>,
    released: Arc<AtomicUsize>,
}

impl Tree {
    fn check(&self) -> Result<(), StorageError> {
        match *self.fail.lock().unwrap() {
            Some(Fail::Error) => Err(StorageError::Denied),
            Some(Fail::Panic) => panic!("callback panic (expected by this test)"),
            _ => Ok(()),
        }
    }
}

struct Reader(Mutex<bool>, Arc<AtomicUsize>);

impl FolderReader for Reader {
    fn next_block(&self) -> Result<Option<FolderBlock>, StorageError> {
        Ok(
            (!std::mem::replace(&mut *self.0.lock().unwrap(), true)).then(|| FolderBlock {
                entries: vec![FolderEntry {
                    name: "private.txt".into(),
                    folder: false,
                    size: 3,
                    modified_ms: 0,
                }],
                left_out: 2,
            }),
        )
    }
    fn release(&self) -> Result<(), StorageError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl FolderSharing for Tree {
    fn resolve(&self, folder: String) -> Result<SharedRoot, ShareError> {
        match folder.as_str() {
            "panic" => panic!("callback panic (expected by this test)"),
            "hidden" => Err(ShareError::Hidden),
            _ => Ok(SharedRoot {
                location: folder,
                name: "top".into(),
            }),
        }
    }
    fn list(&self, _: String, _: Vec<String>) -> Result<Arc<dyn FolderReader>, StorageError> {
        self.check()?;
        Ok(Arc::new(Reader(Mutex::default(), self.released.clone())))
    }
    fn open(&self, _: String, _: Vec<String>) -> Result<Arc<dyn OpenFile>, StorageError> {
        self.check()?;
        Ok(Arc::new(Bytes(Arc::new(b"abc".to_vec()), Fail::No)))
    }
}

fn browsed(n: &mut Node, id: u64) -> BrowseResult {
    n.wait(|e| match e {
        Ev::Browsed(i, r) if *i == id => Some(r.clone()),
        _ => None,
    })
}

#[test]
fn shared_folders_are_listed_and_copied_from() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (disk_a, disk_b) = (Arc::<Disk>::default(), Arc::<Disk>::default());
    let tree = Arc::new(Tree::default());
    let mut a = open_files(da.path(), "a", &disk_a, Some(tree.clone()));
    let mut b = open_files(db.path(), "b", &disk_b, None);
    let uri = link(&mut a);
    b.core.pair_from_uri(uri).unwrap();
    let (ida, idb) = (a.id(), b.id());
    a.connected_to(&idb);
    b.connected_to(&ida);

    assert_eq!(
        a.core.share_folder("hidden".into()),
        Err(ShareError::Hidden)
    );
    assert_eq!(
        a.core.share_folder("panic".into()),
        Err(ShareError::Missing)
    );
    let shared = a.core.share_folder("content://tree/top".into()).unwrap();
    assert!(!format!("{shared:?}").contains("top"));
    assert_eq!(a.core.shared_folders(), vec![shared.clone()]);
    a.core
        .change_peer_grants(
            idb.clone(),
            PeerGrantsChange {
                browse: Some(true),
                ..PeerGrantsChange::default()
            },
        )
        .unwrap();
    b.wait(|e| matches!(e, Ev::Peer(p) if p.may_browse == Some(true)).then_some(()));

    let id = b.core.browse(ida.clone(), shared.id, Vec::new()).unwrap();
    let listed = browsed(&mut b, id);
    assert!(!format!("{listed:?}").contains("private"));
    let BrowseResult::Listed {
        entries,
        left_out,
        more,
    } = listed
    else {
        panic!("not listed");
    };
    assert_eq!((entries.len(), left_out, more), (1, 2, false));
    assert_eq!(entries[0].name, "private.txt");
    assert!(!format!("{:?}", entries[0]).contains("private"));

    let file = CopyFile {
        name: "private.txt".into(),
        size: 3,
    };
    let copy = b
        .core
        .copy_files(ida.clone(), shared.id, Vec::new(), vec![file])
        .unwrap();
    assert!(ended(&mut b, Some(copy)).1.is_empty());
    assert_eq!(
        disk_b.files.lock().unwrap().values().next().unwrap(),
        b"abc"
    );

    for fail in [Fail::Error, Fail::Panic] {
        *tree.fail.lock().unwrap() = Some(fail);
        let id = b.core.browse(ida.clone(), shared.id, Vec::new()).unwrap();
        assert_eq!(
            browsed(&mut b, id),
            BrowseResult::Failed {
                reason: BrowseFailure::NotAvailable
            }
        );
    }

    // The reader of the one list was given back.
    let deadline = Instant::now() + WAIT;
    while tree.released.load(Ordering::SeqCst) < 1 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(a.core.unshare_folder(shared.id));
    assert!(!a.core.unshare_folder(shared.id));
}

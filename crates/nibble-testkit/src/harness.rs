// SPDX-License-Identifier: GPL-3.0-or-later
//! An in-process N-peer harness over `nibble-core`.
//!
//! Every [`Peer`] is a real [`Core`] with its own temporary data directory, bound to
//! 127.0.0.1 with an ephemeral port, discovery off and `loopback_dev` on (loopback addresses
//! from pairing are cached, so peers find each other after a restart). Each has a
//! fake clipboard that records what the core asks to write and submits local copies. Nothing
//! here touches the host network beyond loopback.
//!
//! Waiting is done with [`Peer::wait_until`] (a predicate over the peer's recorded
//! [`Observed`] state, re-evaluated on every event) so a test never sleeps for a fixed time to
//! "let something happen"; the only fixed sleeps are the quiet periods in which something must
//! *not* happen.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nibble_core::pairing::{InitiatorEvent, ResponderEvent};
use nibble_core::{
    BindAddr, BrowseError, BrowseId, ClearClip, Content, Core, CoreConfig, CoreError, CoreListener,
    CoreStatus, DeviceId, DeviceKind, DiagnosticEvent, DiscoveryMode, FileEvent, FileFailure,
    FilePhase, FileSecretStore, FileStorage, FileTransfer, FolderSharing, ImageFormat, ItemId,
    Listing, LocalClip, LocalFiles, LocalShares, PairingUpdate, PeerCounters, PeerInfo, PeerState,
    PlatformHooks, RemoteClip, RemovalReason, SubmitResult, TransferId, TransportConfig,
};
use nibble_sync::Event as SyncEvent;
use nibble_transport::Timeouts;
use nibble_transport::dial::DialTiming;

/// The default timeout of the wait helpers.
pub const WAIT: Duration = Duration::from_secs(20);

/// One write of the fake clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Write {
    /// The item.
    pub id: ItemId,
    /// The device the core says it came from.
    pub from: DeviceId,
    /// The text, empty for an image. (Test data only; the harness is the only place that keeps
    /// content.)
    pub text: String,
    /// What was written.
    pub content: Content,
}

/// Everything a peer's listener has seen, in order.
#[derive(Debug, Default)]
pub struct Observed {
    /// Every write of the fake clipboard (items applied from remote peers), in order.
    pub writes: Vec<Write>,
    /// The clipboard now (the last write, or a local copy; cleared by TTL).
    pub clipboard: Option<String>,
    /// TTL clears requested by the core.
    pub clears: Vec<ClearClip>,
    /// The latest known state of each peer.
    pub peers: BTreeMap<DeviceId, PeerInfo>,
    /// How often each peer's state was reported.
    pub peer_events: BTreeMap<DeviceId, u32>,
    /// How often each peer became `Connected`.
    pub connected_count: BTreeMap<DeviceId, u32>,
    /// Peers removed (with the reason).
    pub removed: Vec<(DeviceId, RemovalReason)>,
    /// Pairing updates not yet consumed by [`Peer::take_pairing`].
    pub pairing: VecDeque<PairingUpdate>,
    /// `CoreStatus::Started` events seen.
    pub started: u32,
    /// Every diagnostic event.
    pub diag: Vec<DiagnosticEvent>,
    /// Local copies the core has not reported yet: the text, `None` for an image.
    pending: VecDeque<Option<String>>,
    /// The latest report of each file transfer.
    pub files: BTreeMap<TransferId, FileTransfer>,
    /// The answers to [`Peer::browse`].
    pub browsed: BTreeMap<BrowseId, Result<Listing, BrowseError>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<Observed>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Observed> {
        self.state.lock().unwrap()
    }

    fn update(&self, f: impl FnOnce(&mut Observed)) {
        f(&mut self.lock());
        self.cv.notify_all();
    }
}

/// The listener of a peer: records everything, writes remote items to the fake clipboard.
struct Recorder(Arc<Shared>);

impl CoreListener for Recorder {
    fn on_remote_clip(&self, clip: RemoteClip) {
        self.0.update(|o| {
            o.clipboard = clip.text().map(str::to_owned);
            o.writes.push(Write {
                id: clip.id,
                from: clip.from,
                text: clip.text().unwrap_or_default().to_owned(),
                content: clip.content,
            });
        });
    }
    fn on_clear_clip(&self, clear: ClearClip) {
        self.0.update(|o| o.clears.push(clear));
    }
    fn on_peer_state(&self, peer: PeerInfo) {
        self.0.update(|o| {
            if peer.state == PeerState::Connected
                && o.peers
                    .get(&peer.id)
                    .is_none_or(|p| p.state != PeerState::Connected)
            {
                *o.connected_count.entry(peer.id).or_default() += 1;
            }
            *o.peer_events.entry(peer.id).or_default() += 1;
            o.peers.insert(peer.id, peer);
        });
    }
    fn on_peer_removed(&self, peer: DeviceId, reason: RemovalReason) {
        self.0.update(|o| {
            o.peers.remove(&peer);
            o.removed.push((peer, reason));
        });
    }
    fn on_pairing(&self, update: PairingUpdate) {
        self.0.update(|o| o.pairing.push_back(update));
    }
    fn on_status(&self, status: CoreStatus) {
        if matches!(status, CoreStatus::Started { .. }) {
            self.0.update(|o| o.started += 1);
        }
    }
    fn on_diagnostic(&self, event: DiagnosticEvent) {
        self.0.update(|o| {
            // The core took a local copy. Writes it asked for before that are older than the
            // copy, but may only have reached us after it: put the copy back, as a real
            // clipboard would hold it. Newer writes follow this event.
            if matches!(
                event,
                DiagnosticEvent::Sync(
                    SyncEvent::LocalItemCreated { .. } | SyncEvent::LocalSkipped { .. }
                )
            ) && let Some(copy) = o.pending.pop_front()
            {
                o.clipboard = copy;
            }
            o.diag.push(event);
        });
    }
    fn on_files(&self, event: FileEvent) {
        let (FileEvent::Asked(t) | FileEvent::Progress(t) | FileEvent::Ended(t)) = event;
        self.0.update(|o| {
            o.files.insert(t.id, t);
        });
    }
    fn on_browsed(&self, id: BrowseId, result: Result<Listing, BrowseError>) {
        self.0.update(|o| {
            o.browsed.insert(id, result);
        });
    }
}

/// Received files go to this storage, and shared folders are opened by this.
struct Hooks(Arc<dyn FileStorage>, Arc<dyn FolderSharing>);

impl PlatformHooks for Hooks {
    fn file_storage(&self) -> Option<Arc<dyn FileStorage>> {
        Some(self.0.clone())
    }
    fn folder_sharing(&self, _: &Path) -> Option<Arc<dyn FolderSharing>> {
        Some(self.1.clone())
    }
}

/// The core configuration of every harness peer: loopback only, discovery off, short timeouts
/// and dial timing (the values of the core end-to-end tests).
pub fn test_config(dir: &Path, name: &str, kind: DeviceKind) -> CoreConfig {
    CoreConfig {
        data_dir: Some(dir.to_path_buf()),
        name: Some(name.into()),
        kind: Some(kind),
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
                tcp_delay_ms: 300,
                tcp_delay_again_ms: 100,
                backoff_initial_ms: 100,
                backoff_max_ms: 1_000,
                ..DialTiming::default()
            },
            ..TransportConfig::default()
        },
        ..CoreConfig::default()
    }
}

/// The same behind a network that lets no UDP in.
pub fn without_udp(mut cfg: CoreConfig) -> CoreConfig {
    cfg.transport.datagram_filter = Some(Arc::new(|_| false));
    cfg
}

/// One in-process device: a core, a data directory and a fake clipboard.
pub struct Peer {
    /// A label for failure messages.
    pub name: String,
    /// Its device kind.
    pub kind: DeviceKind,
    /// Its data directory.
    pub dir: PathBuf,
    core: Option<Core>,
    shared: Arc<Shared>,
    cfg: CoreConfig,
    storage: Arc<dyn FileStorage>,
    sharing: Arc<dyn FolderSharing>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Peer {
    /// Start a peer in `dir` (created if missing) and wait for `Started`.
    pub fn start(dir: &Path, name: &str, kind: DeviceKind) -> Peer {
        Self::start_with(test_config(dir, name, kind))
    }

    /// Start a peer with a custom configuration.
    pub fn start_with(cfg: CoreConfig) -> Peer {
        let mut p = Self::open_with(cfg).expect("core opens");
        p.start_core();
        p
    }

    /// Open (not start) a peer.
    pub fn open_with(cfg: CoreConfig) -> Result<Peer, CoreError> {
        let dir = cfg.data_dir.clone().expect("data dir");
        let mut p = Peer {
            name: cfg.name.clone().unwrap_or_default(),
            kind: cfg.kind.unwrap_or(DeviceKind::Desktop),
            storage: Arc::new(LocalFiles::in_folder(dir.join("received"))),
            sharing: Arc::new(LocalShares::new([dir.clone()])),
            dir,
            core: None,
            shared: Arc::new(Shared::default()),
            cfg,
        };
        p.open_core()?;
        Ok(p)
    }

    fn open_core(&mut self) -> Result<(), CoreError> {
        self.shared = Arc::new(Shared::default());
        let secrets = Arc::new(FileSecretStore::in_data_dir(&self.dir)?);
        let listener = Arc::new(Recorder(self.shared.clone()));
        self.core = Some(Core::new(
            self.cfg.clone(),
            secrets,
            listener,
            Arc::new(Hooks(self.storage.clone(), self.sharing.clone())),
        )?);
        Ok(())
    }

    /// Start the opened core and wait for `Started`.
    pub fn start_core(&mut self) {
        let before = self.shared.lock().started;
        self.core().start();
        self.wait_until("core started", |o| o.started > before);
    }

    /// Stop the core (with a goodbye to every peer) and drop it. The fake clipboard and every
    /// recorded event are discarded; the data directory stays.
    pub fn stop(&mut self) {
        if let Some(core) = self.core.take() {
            core.shutdown(Duration::from_secs(5));
        }
    }

    /// Stop and start again over the same data directory (same identity, same pins).
    pub fn restart(&mut self) {
        self.stop();
        self.open_core().expect("core reopens");
        self.start_core();
    }

    /// Close the opened core (if any), open a fresh one over the same directory without starting
    /// it. Together with [`Peer::begin_start`] and [`Peer::finish_start`] this lets a test start
    /// several peers at the same moment (see [`restart_together`]).
    pub fn reopen(&mut self) {
        self.stop();
        self.open_core().expect("core reopens");
    }

    /// Ask the opened core to start, without waiting.
    pub fn begin_start(&self) {
        self.core().start();
    }

    /// Wait until the core asked to start by [`Peer::begin_start`] is running.
    pub fn finish_start(&self) {
        self.wait_until("core started", |o| o.started > 0);
    }

    /// Restart with another storage for received files.
    pub fn restart_with_storage(&mut self, storage: Arc<dyn FileStorage>) {
        self.storage = storage;
        self.restart();
    }

    /// Restart with another way to open shared folders.
    pub fn restart_with_sharing(&mut self, sharing: Arc<dyn FolderSharing>) {
        self.sharing = sharing;
        self.restart();
    }

    /// Look into the shared folders of `peer` and wait for the answer.
    pub fn browse(
        &self,
        peer: DeviceId,
        folder: u32,
        path: &[&str],
    ) -> Result<Listing, BrowseError> {
        let path = path.iter().map(|n| (*n).to_owned()).collect();
        let id = self.core().browse(&peer, folder, path).expect("asked");
        let mut found = None;
        self.wait_until_for(4 * WAIT, |o| {
            found = o.browsed.remove(&id);
            found.is_some()
        });
        found.expect("an answer")
    }

    /// The default folder for received files.
    pub fn received(&self) -> PathBuf {
        self.dir.join("received")
    }

    /// Wait until the transfer `pick` accepts is over; the names and failures.
    pub fn wait_files(
        &self,
        pick: impl Fn(&FileTransfer) -> bool,
    ) -> (Vec<String>, Vec<(u32, FileFailure)>) {
        let mut found = None;
        let ok = self.wait_until_for(3 * WAIT, |o| {
            found = o
                .files
                .values()
                .filter(|t| pick(t))
                .find_map(|t| match &t.phase {
                    FilePhase::Ended { saved, failed } => Some((saved.clone(), failed.clone())),
                    _ => None,
                });
            found.is_some()
        });
        assert!(
            ok,
            "{}: files not over: {:?}",
            self.name,
            self.observe(|o| o.files.clone())
        );
        found.expect("over")
    }

    /// The core.
    pub fn core(&self) -> &Core {
        self.core.as_ref().expect("peer is stopped")
    }

    /// The device ID.
    pub fn id(&self) -> DeviceId {
        self.core().identity().device_id
    }

    /// The bound address.
    pub fn addr(&self) -> std::net::SocketAddr {
        self.core().diagnostics().local_addr.expect("started")
    }

    /// A snapshot of the recorded state, under the lock.
    pub fn observe<T>(&self, f: impl FnOnce(&Observed) -> T) -> T {
        f(&self.shared.lock())
    }

    /// Wait until `pred` holds over the recorded state (re-checked on every event); panics with
    /// `what` after [`WAIT`].
    pub fn wait_until(&self, what: &str, pred: impl FnMut(&mut Observed) -> bool) {
        assert!(
            self.wait_until_for(WAIT, pred),
            "{}: timed out after {WAIT:?} waiting for {what}",
            self.name
        );
    }

    /// [`Peer::wait_until`] with a timeout; returns whether `pred` held in time.
    pub fn wait_until_for(
        &self,
        wait: Duration,
        mut pred: impl FnMut(&mut Observed) -> bool,
    ) -> bool {
        let deadline = Instant::now() + wait;
        let mut guard = self.shared.lock();
        loop {
            if pred(&mut guard) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            guard = self.shared.cv.wait_timeout(guard, left).unwrap().0;
        }
    }

    /// Wait for a pairing update accepted by `f` and remove it from the queue.
    pub fn take_pairing<T>(&self, what: &str, mut f: impl FnMut(&PairingUpdate) -> Option<T>) -> T {
        let mut out = None;
        self.wait_until(what, |o| {
            if let Some(i) = o.pairing.iter().position(|u| f(u).is_some()) {
                let u = o.pairing.remove(i).unwrap();
                out = f(&u);
                true
            } else {
                false
            }
        });
        out.expect("matched")
    }

    /// Wait until the session with `peer` is up.
    pub fn wait_connected(&self, peer: DeviceId) {
        self.wait_until(&format!("session with {}", peer.to_display()), |o| {
            o.peers
                .get(&peer)
                .is_some_and(|p| p.state == PeerState::Connected)
        });
    }

    /// Wait until no session with `peer` is up.
    pub fn wait_disconnected(&self, peer: DeviceId) {
        self.wait_until(&format!("session with {} to end", peer.to_display()), |o| {
            o.peers
                .get(&peer)
                .is_none_or(|p| p.state != PeerState::Connected)
        });
    }

    /// A local copy (the user copied `text`): the fake clipboard holds it and the core is told.
    pub fn copy(&self, text: &str) -> SubmitResult {
        self.user_copy(Some(text.to_owned()), LocalClip::text(text))
    }

    /// Copy an image.
    pub fn copy_image(&self, format: ImageFormat, data: Arc<[u8]>) -> SubmitResult {
        self.user_copy(None, LocalClip::image(format, data))
    }

    fn user_copy(&self, holds: Option<String>, clip: LocalClip) -> SubmitResult {
        // Noted before the core can report it.
        self.shared.update(|o| {
            o.clipboard.clone_from(&holds);
            o.pending.push_back(holds);
        });
        let result = self.core().submit_local_clip(clip);
        if result != SubmitResult::Queued {
            // The core reports nothing about a copy it did not take.
            self.shared.update(|o| {
                o.pending.pop_back();
            });
        }
        result
    }

    /// Wait until an image with these bytes was written; returns that write.
    pub fn wait_image(&self, data: &[u8]) -> Write {
        let mut found = None;
        self.wait_until(&format!("image of {} bytes", data.len()), |o| {
            let is =
                |w: &&Write| matches!(&w.content, Content::Image { data: d, .. } if d[..] == *data);
            found = o.writes.iter().rev().find(is).cloned();
            found.is_some()
        });
        found.expect("write")
    }

    /// Wait until the clipboard holds `text`; returns the write that put it there.
    pub fn wait_clipboard(&self, text: &str) -> Write {
        let mut found = None;
        self.wait_until(&format!("clipboard of {} bytes", text.len()), |o| {
            found = o.writes.iter().rev().find(|w| w.text == text).cloned();
            found.is_some() && o.clipboard.as_deref() == Some(text)
        });
        found.expect("write")
    }

    /// The clipboard now.
    pub fn clipboard(&self) -> Option<String> {
        self.observe(|o| o.clipboard.clone())
    }

    /// How many remote items the fake clipboard has been asked to write.
    pub fn write_count(&self) -> usize {
        self.observe(|o| o.writes.len())
    }

    /// The per-peer counters of the diagnostics snapshot (zero if there was no activity).
    pub fn counters(&self, peer: DeviceId) -> PeerCounters {
        self.core()
            .diagnostics()
            .peers
            .into_iter()
            .find(|(p, _)| *p == peer)
            .map(|(_, c)| c)
            .unwrap_or_default()
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pair `r` (opens a pairing window, responder) with `i` (initiator, dials the link) and wait
/// until both sides hold the pairing and have a session.
pub fn pair(r: &Peer, i: &Peer) {
    r.core().open_pairing_window().expect("window");
    let uri = r.take_pairing("pairing window", |u| match u {
        PairingUpdate::WindowOpened { uri, expires_in } => {
            assert!(*expires_in > Duration::ZERO);
            Some(uri.expose().to_owned())
        }
        _ => None,
    });
    let handle = i.core().pair_from_uri(&uri).expect("pair_from_uri");
    let info = i
        .take_pairing("initiator result", |u| match u {
            PairingUpdate::Initiator {
                handle: h,
                event: InitiatorEvent::Finished(res),
            } if *h == handle => Some(res.clone()),
            _ => None,
        })
        .unwrap_or_else(|e| panic!("{}: pairing failed: {e:?}", i.name));
    assert!(info.peer_confirmed, "R closed with PAIRED");
    assert_eq!(info.peer.pk.device_id(), r.id());
    r.take_pairing("responder result", |u| match u {
        PairingUpdate::Responder(ResponderEvent::Paired { info, .. }) => Some(info.clone()),
        _ => None,
    });
    r.wait_connected(i.id());
    i.wait_connected(r.id());
}

/// A set of peers in one temporary directory tree.
pub struct Net {
    _root: tempfile::TempDir,
    /// The peers, in creation order.
    pub peers: Vec<Peer>,
}

impl std::fmt::Debug for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Net").field("peers", &self.peers).finish()
    }
}

impl Net {
    /// `kinds.len()` started, unpaired peers named `p0`, `p1`, ...
    pub fn new(kinds: &[DeviceKind]) -> Net {
        Self::with(kinds, |_, cfg| cfg)
    }

    /// [`Net::new`] with `f` applied to the configuration of each peer.
    pub fn with(kinds: &[DeviceKind], f: impl Fn(usize, CoreConfig) -> CoreConfig) -> Net {
        // Without the leading dot: nothing in a hidden folder can be shared.
        let root = tempfile::Builder::new()
            .prefix("nibble-test-")
            .tempdir()
            .expect("tempdir");
        let peers = kinds
            .iter()
            .enumerate()
            .map(|(i, k)| {
                let name = format!("p{i}");
                Peer::start_with(f(i, test_config(&root.path().join(&name), &name, *k)))
            })
            .collect();
        Net { _root: root, peers }
    }

    /// `n` desktop peers, every pair paired (the lower index is the responder), all sessions up.
    pub fn full_mesh(n: usize) -> Net {
        let net = Net::new(&vec![DeviceKind::Desktop; n]);
        for a in 0..n {
            for b in a + 1..n {
                pair(&net.peers[a], &net.peers[b]);
            }
        }
        for p in &net.peers {
            for q in &net.peers {
                if p.id() != q.id() {
                    p.wait_connected(q.id());
                }
            }
        }
        net
    }

    /// The root directory of the peers' data directories.
    pub fn root(&self) -> &Path {
        self._root.path()
    }
}

/// Stop every peer, then start them all again over their data directories within the same few
/// microseconds, so any dial rule that depends on timing is exercised.
pub fn restart_together(peers: &mut [&mut Peer]) {
    for p in peers.iter_mut() {
        p.reopen();
    }
    for p in peers.iter() {
        p.begin_start();
    }
    for p in peers.iter() {
        p.finish_start();
    }
}

#[cfg(test)]
mod tests {
    use nibble_core::ItemId;

    use super::*;

    /// A remote write the core asked for before it saw our copy reaches us after it.
    #[test]
    fn late_older_write_does_not_replace_a_copy() {
        let shared = Arc::new(Shared::default());
        let listener = Recorder(shared.clone());
        let origin = DeviceId::from_bytes(&[2; 16]).unwrap();
        let id = ItemId::from(nibble_sync::ClipItemId {
            origin: nibble_sync::DeviceId([2; 16]),
            counter: 1,
        });
        let write = |text: &str| RemoteClip {
            id,
            from: origin,
            content: Content::Text(text.into()),
            sensitive: false,
            ttl_seconds: 0,
        };
        shared.update(|o| {
            o.clipboard = Some("mine".into());
            o.pending.push_back(Some("mine".into()));
        });
        listener.on_remote_clip(write("older"));
        listener.on_diagnostic(DiagnosticEvent::Sync(SyncEvent::LocalItemCreated {
            id: nibble_sync::ClipItemId {
                origin: nibble_sync::DeviceId([1; 16]),
                counter: 1,
            },
            offered: 1,
        }));
        assert_eq!(shared.lock().clipboard.as_deref(), Some("mine"));
        listener.on_remote_clip(write("newer"));
        assert_eq!(shared.lock().clipboard.as_deref(), Some("newer"));
    }
}

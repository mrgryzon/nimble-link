// SPDX-License-Identifier: GPL-3.0-or-later
//! [`Core`]: the handle. It owns the tokio runtime, the event thread and the actor task; every
//! method is synchronous and returns at once (it reads a snapshot or enqueues a command).

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nibble_crypto::{
    DeviceId, DiscKey, Identity, PairingCode, PairingUri, SharedPins, current_epoch,
};
use nibble_discovery::ManualAddress;
use nibble_proto::limits::MAX_FILE_SIZE;
use nibble_proto::v1::{DeviceKind, FsRequest, Sensitivity};
use nibble_proto::validate::fs_request;
use nibble_sync::policy::{DEFAULT_MAX_SEND_BYTES, contains_pairing_uri};
use nibble_sync::{Engine, Hlc, PersistentState};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use zeroize::Zeroizing;

use crate::actor::{Actor, Cmd, OwnDisc, PairWith};
use crate::api::{
    Content, CoreConfig, CoreError, DeviceIdentity, Diagnostics, ItemId, ListenPolicy, LocalClip,
    MAX_IMAGE_BYTES_CEILING, NetworkEvent, PairingHandle, PeerCounters, PeerGrants,
    PeerGrantsChange, PeerInfo, PeerState, PlatformDiscoveryEvent, SessionDiag, Settings,
    SkipReason, SubmitResult, WaitingClip,
};
use crate::events::{Dispatch, EventTx, Log};
use crate::files::records::{CopyFrom, Records};
use crate::files::state::{Files, MAX_SEND, Now};
use crate::files::{FileSource, FileStorage, FileTransfer, TransferId};
use crate::fsutil::{self, DirLock};
use crate::platform::{CoreListener, PlatformHooks, SecretError, SecretStore};
use crate::share::serve::Sharing;
use crate::share::{
    BrowseError, BrowseId, FolderSharing, Listing, MAX_SHARED_FOLDERS, ShareError, SharedFolder,
    shared_name,
};
use crate::store::{Disk, PeerRecord, PeerTable, keys};

pub(crate) fn sync_id(id: &DeviceId) -> nibble_sync::DeviceId {
    nibble_sync::DeviceId(*id.as_bytes())
}

pub(crate) fn crypto_id(id: nibble_sync::DeviceId) -> DeviceId {
    DeviceId::from_bytes(&id.0).expect("16 bytes")
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `nibble_crypto::content_hash` for the sync engine (05 §5.2): the only implementation.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CryptoHasher;

impl nibble_sync::ContentHasher for CryptoHasher {
    fn content_hash(&self, mime: &str, data: &[u8]) -> nibble_sync::ContentHash {
        let h = nibble_crypto::content_hash(mime, data).or_else(|_| {
            // Empty or non-UTF-8 "text": the engine rejects such data before it matters; give
            // it a hash under another MIME label so it can never equal a valid text's hash.
            nibble_crypto::content_hash("application/x-nibble-invalid", data)
        });
        nibble_sync::ContentHash(h.map(|h| *h.as_bytes()).unwrap_or([0; 32]))
    }
}

/// What the actor publishes for the synchronous queries.
#[derive(Debug, Default, Clone)]
pub(crate) struct StatusSnap {
    pub running: bool,
    pub local_addr: Option<SocketAddr>,
    pub per_install_port: bool,
    pub tcp_listening: bool,
    pub sessions: BTreeMap<DeviceId, SessionDiag>,
    /// [`PeerInfo::may_browse`] of the sessions that have a value.
    pub may_browse: BTreeMap<DeviceId, bool>,
    pub counters: BTreeMap<DeviceId, PeerCounters>,
    pub local_items: u64,
    pub pin_failures: u64,
    pub last_errors: Vec<String>,
    pub discovery_backend: &'static str,
}

/// State shared between the handle and the actor.
pub(crate) struct Shared {
    pub identity: Arc<Identity>,
    pub settings: RwLock<Settings>,
    pub table: Arc<PeerTable>,
    pub status: RwLock<StatusSnap>,
    pub running: AtomicBool,
    pub pair_busy: AtomicBool,
    pub max_image_bytes: AtomicU64,
    /// The items that wait for the user, as the actor last published them.
    pub waiting: RwLock<Vec<WaitingClip>>,
    pub transport: Mutex<Option<nibble_transport::Transport>>,
    /// The transfers, as the actor last published them.
    pub files: RwLock<Vec<FileTransfer>>,
    pub file_folder: RwLock<Option<String>>,
    /// Our shared folders. A change counts at once; the actor writes it down.
    pub shared: RwLock<Vec<SharedFolder>>,
}

impl Shared {
    pub(crate) fn settings(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn shared(&self) -> Vec<SharedFolder> {
        self.shared
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn status(&self) -> StatusSnap {
        self.status
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn peer_info(
        &self,
        rec: &PeerRecord,
        connected: bool,
        may_browse: Option<bool>,
    ) -> PeerInfo {
        let fp = rec.pk.fingerprint();
        PeerInfo {
            id: rec.id(),
            name: rec.name.clone(),
            kind: rec.kind,
            fingerprint: fp.full(),
            fingerprint_short: fp.short(),
            state: if connected {
                PeerState::Connected
            } else if rec.unconfirmed {
                PeerState::Unconfirmed
            } else {
                PeerState::Offline
            },
            last_seen_unix: rec.last_seen,
            paired_at_unix: rec.paired_at,
            grants: rec.grants,
            files: rec.files,
            browse: rec.browse,
            may_browse,
        }
    }
}

/// The Nibble Link core: one per device (and data directory). See the crate docs for the
/// threading model and which calls may block.
pub struct Core {
    shared: Arc<Shared>,
    cmd: mpsc::UnboundedSender<Cmd>,
    rt: Option<tokio::runtime::Runtime>,
    next_handle: AtomicU64,
    hooks: Arc<dyn PlatformHooks>,
    storage: Option<Arc<dyn FileStorage>>,
    default_folder: Option<String>,
    file_ids: Arc<AtomicU64>,
    sharing: Option<Arc<dyn FolderSharing>>,
    /// Requests to look into the folders of others.
    browsing: Arc<Mutex<HashMap<u64, AbortHandle>>>,
    events: EventTx,
    _lock: DirLock,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("device", &self.shared.identity.device_id())
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

fn default_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Nibble device".to_owned())
}

fn load_or_create_disc(
    secrets: &dyn SecretStore,
    key: &str,
    create: bool,
) -> Result<Option<DiscKey>, CoreError> {
    match secrets.load(key)? {
        Some(b) => match DiscKey::from_bytes(&b) {
            Some(k) => Ok(Some(k)),
            None if create => {
                let k = DiscKey::generate();
                secrets.store(key, k.as_bytes())?;
                Ok(Some(k))
            }
            None => Ok(None),
        },
        None if create => {
            let k = DiscKey::generate();
            secrets.store(key, k.as_bytes())?;
            Ok(Some(k))
        }
        None => Ok(None),
    }
}

impl Core {
    /// Open (or create) the state in the data directory and set up the runtime. Nothing is bound
    /// and nothing goes on the network until [`Core::start`].
    ///
    /// Loads or creates the identity and our `disc_key` through `secrets` (a failing or
    /// insecure secret store is an error: the identity is never silently replaced), loads the
    /// peer store, settings and address cache (invalid entries are dropped and reported as
    /// [`crate::DiagnosticEvent::Storage`] events), and locks the directory.
    ///
    /// Blocks for the file I/O of loading (milliseconds).
    pub fn new(
        config: CoreConfig,
        secrets: Arc<dyn SecretStore>,
        listener: Arc<dyn CoreListener>,
        hooks: Arc<dyn PlatformHooks>,
    ) -> Result<Core, CoreError> {
        let dir = config
            .resolved_data_dir()
            .ok_or_else(|| CoreError::DataDir("no home directory".into()))?;
        fsutil::ensure_private_dir(&dir).map_err(|e| CoreError::DataDir(e.to_string()))?;
        let lock = DirLock::acquire(&dir)
            .map_err(|e| CoreError::DataDir(e.to_string()))?
            .ok_or(CoreError::DataDirInUse)?;

        let identity = match secrets.load(keys::IDENTITY)? {
            Some(seed) => Identity::from_secret_bytes(&seed).map_err(|_| CoreError::Identity)?,
            None => {
                let id = Identity::generate();
                secrets.store(keys::IDENTITY, &id.secret_bytes()[..])?;
                id
            }
        };
        let identity = Arc::new(identity);
        let disk = Arc::new(Disk::new(dir.clone(), secrets.clone()));
        let mut problems = Vec::new();
        let mut state = disk.load_state(&mut problems);

        let current = load_or_create_disc(&*secrets, keys::DISC_KEY, true)?
            .ok_or(CoreError::Secrets(SecretError::Backend("disc key".into())))?;
        let prev = load_or_create_disc(&*secrets, keys::DISC_KEY_PREV, false)?;
        let epoch = current_epoch();
        if state.disc_epoch_start == 0 || state.disc_epoch_start > epoch.saturating_add(1) {
            state.disc_epoch_start = epoch;
        }
        let own_disc = OwnDisc {
            current,
            prev,
            epoch_start: state.disc_epoch_start,
        };

        let name = config
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| state.name.clone())
            .unwrap_or_else(default_name);
        let name = crate::store::truncate_name(&name);
        let kind = config
            .kind
            .or_else(|| state.kind.map(crate::store::device_kind))
            .filter(|k| *k != DeviceKind::Unspecified)
            .unwrap_or(DeviceKind::Desktop);
        let extra: Vec<nibble_crypto::IpPrefix> = state
            .extra_local_prefixes
            .iter()
            .filter_map(|p| p.parse().ok())
            .collect();
        state.name = Some(name.clone());
        state.kind = Some(kind as i32);
        if state.port.is_none() {
            state.port = Some(nibble_transport::random_install_port());
        }
        if let Err(e) = disk.save_state(&state) {
            problems.push(e);
        }

        let peers = disk.load_peers(&identity.public_key(), &mut problems);
        let cache = disk.load_cache(&peers, extra.clone(), &mut problems);
        let pins = SharedPins::new(peers.values().map(|p| p.pk));
        let mut engine = Engine::new(
            nibble_sync::Config {
                watches_clipboard: config.watches_clipboard,
                max_image_bytes: config.max_image_bytes.min(MAX_IMAGE_BYTES_CEILING),
                ..nibble_sync::Config::new(sync_id(&identity.device_id()))
            },
            CryptoHasher,
            PersistentState {
                counter_reserved: state.counter_reserved,
                hlc: Hlc(state.hlc),
            },
        );
        for p in peers.values() {
            engine.set_peer_policy(sync_id(&p.id()), p.grants);
        }
        let storage = hooks.file_storage();
        let default_folder = storage.as_ref().map(|s| {
            s.default_folder().unwrap_or_else(|e| {
                problems.push(format!("the folder for received files: {e}"));
                String::new()
            })
        });
        let sharing = hooks.folder_sharing(&dir);
        let shared_folders = crate::store::shared_folders(&state.shared, &mut problems);
        let records = Arc::new(Records::new(&dir));
        let file_ids = Arc::new(AtomicU64::new(1));
        let files = Files::new(
            default_folder.clone(),
            state.file_folder.clone(),
            peers.values().map(|p| (p.id(), p.files)),
            records.load(&mut problems),
            file_ids.clone(),
            Now {
                at: std::time::Instant::now(),
                unix: now_unix(),
            },
        );
        let table = Arc::new(PeerTable::new(peers, disk.clone()));
        let settings = Settings {
            name,
            kind,
            extra_local_prefixes: extra,
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("nibble-rt")
            .enable_all()
            .build()
            .map_err(|e| CoreError::Runtime(e.to_string()))?;
        let events = EventTx::spawn(listener, hooks.clone())
            .map_err(|e| CoreError::Runtime(e.to_string()))?;
        let log = Log::new(events.clone(), config.listener_log_level);

        let shared = Arc::new(Shared {
            identity: identity.clone(),
            settings: RwLock::new(settings),
            table,
            status: RwLock::new(StatusSnap::default()),
            running: AtomicBool::new(false),
            pair_busy: AtomicBool::new(false),
            max_image_bytes: AtomicU64::new(config.max_image_bytes.min(MAX_IMAGE_BYTES_CEILING)),
            waiting: RwLock::new(Vec::new()),
            transport: Mutex::new(None),
            files: RwLock::new(Vec::new()),
            file_folder: RwLock::new(state.file_folder.clone()),
            shared: RwLock::new(shared_folders),
        });
        for p in problems {
            log.warn(format!("storage: {p}"));
            events.send(Dispatch::Diag(crate::api::DiagnosticEvent::Storage {
                problem: p,
            }));
        }
        log.info(format!(
            "core ready: device {} with {} peers",
            identity.device_id(),
            shared.table.list().len()
        ));
        let (cmd, cmd_rx) = mpsc::unbounded_channel();
        let actor = Actor::new(
            config,
            shared.clone(),
            disk,
            state,
            own_disc,
            cache,
            engine,
            crate::actor::FileParts {
                files,
                records,
                storage: storage.clone(),
                sharing: Sharing::new(sharing.clone()),
            },
            pins,
            hooks.clone(),
            events.clone(),
            log,
            cmd_rx,
        );
        rt.spawn(actor.run());
        Ok(Core {
            shared,
            cmd,
            rt: Some(rt),
            next_handle: AtomicU64::new(1),
            hooks,
            storage,
            default_folder,
            file_ids,
            sharing,
            browsing: Arc::default(),
            events,
            _lock: lock,
        })
    }

    fn send(&self, c: Cmd) {
        let _ = self.cmd.send(c);
    }

    /// Change where to sync ([`ListenPolicy`]). Takes effect at once; live sessions end when the
    /// core becomes silent. Setting [`ListenPolicy::OpenWhenSeen`] again changes nothing; to
    /// forget that a peer was seen, send [`crate::NetworkEvent::Moved`].
    pub fn set_listen_policy(&self, policy: ListenPolicy) {
        self.send(Cmd::SetListenPolicy(policy));
    }

    /// Running, with nothing bound ([`ListenPolicy`]).
    pub fn is_silent(&self) -> bool {
        self.is_running() && self.shared.status().local_addr.is_none()
    }

    /// Bind the endpoint, start discovery and connect to peers. Idempotent; the result arrives
    /// as [`crate::CoreStatus::Started`] or `StartFailed`.
    pub fn start(&self) {
        self.send(Cmd::Start);
    }

    /// Close every session (`SHUTTING_DOWN`), stop discovery, persist. Idempotent; the core can
    /// be started again. [`crate::CoreStatus::Stopped`] follows.
    pub fn stop(&self) {
        self.send(Cmd::Stop { done: None });
    }

    /// [`Core::stop`], wait (at most `timeout`) until it is done, then shut the runtime down.
    /// **Blocks** for up to `timeout` plus 1 s; for CLI and tests, not for UI or async threads
    /// (inside a tokio runtime it does not wait). Dropping a `Core` without it closes
    /// connections without a goodbye.
    pub fn shutdown(mut self, timeout: Duration) {
        let in_async = tokio::runtime::Handle::try_current().is_ok();
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Cmd::Stop { done: Some(tx) });
        if let Some(rt) = self.rt.take() {
            if in_async {
                rt.shutdown_background();
            } else {
                let _ = rx.recv_timeout(timeout);
                rt.shutdown_timeout(Duration::from_secs(1));
            }
        }
    }

    /// Wait (at most `timeout`) until every command queued before this call is handled and what
    /// it changes is written, so that dropping the core cannot lose an [`Core::unpair`],
    /// [`Core::set_settings`] or [`Core::set_peer_grants`]. A failed write is reported through
    /// the listener as usual. `false` if that did not happen in time.
    /// **Blocks**; inside a tokio runtime it does not wait and returns `false`.
    pub fn flush(&self, timeout: Duration) -> bool {
        if tokio::runtime::Handle::try_current().is_ok() {
            return false;
        }
        let (done, rx) = std::sync::mpsc::channel();
        self.send(Cmd::Flush { done });
        rx.recv_timeout(timeout).is_ok()
    }

    /// Whether the core is running (between `Started` and `stop`).
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// This device: ID, fingerprints, name, kind.
    pub fn identity(&self) -> DeviceIdentity {
        let pk = self.shared.identity.public_key();
        let fp = pk.fingerprint();
        let s = self.shared.settings();
        DeviceIdentity {
            device_id: pk.device_id(),
            public_key: pk,
            fingerprint: fp.full(),
            fingerprint_short: fp.short(),
            name: s.name,
            kind: s.kind,
        }
    }

    /// The current settings.
    pub fn settings(&self) -> Settings {
        self.shared.settings()
    }

    /// Change the settings (persisted; a new name is announced to connected peers with
    /// `DeviceInfoUpdate`). The name must not be empty; it is cut to 64 bytes.
    pub fn set_settings(&self, settings: Settings) -> Result<(), CoreError> {
        if settings.name.trim().is_empty() {
            return Err(CoreError::InvalidSetting("empty name"));
        }
        if settings.extra_local_prefixes.len() > 32 {
            return Err(CoreError::InvalidSetting("too many extra local prefixes"));
        }
        // 03 §3.1 (SR2-08): /0, IPv4 shorter than /8 and IPv6 shorter than /16 are refused.
        if !settings
            .extra_local_prefixes
            .iter()
            .all(nibble_crypto::IpPrefix::is_valid_extra_local)
        {
            return Err(CoreError::InvalidSetting(
                "extra local prefix too broad (minimum /8 for IPv4, /16 for IPv6)",
            ));
        }
        self.send(Cmd::SetSettings(settings));
        Ok(())
    }

    /// The paired devices.
    pub fn peers(&self) -> Vec<PeerInfo> {
        let st = self.shared.status();
        self.shared
            .table
            .list()
            .iter()
            .map(|r| {
                let id = r.id();
                let may_browse = st.may_browse.get(&id).copied();
                self.shared
                    .peer_info(r, st.sessions.contains_key(&id), may_browse)
            })
            .collect()
    }

    /// One paired device.
    pub fn peer(&self, id: &DeviceId) -> Option<PeerInfo> {
        let st = self.shared.status();
        let connected = st.sessions.contains_key(id);
        let may_browse = st.may_browse.get(id).copied();
        self.shared
            .table
            .get(id)
            .map(|r| self.shared.peer_info(&r, connected, may_browse))
    }

    /// Open a pairing window (we are the responder): the URI arrives as
    /// [`crate::PairingUpdate::WindowOpened`], then progress and the result. Opening another one
    /// replaces it. Needs a running core.
    pub fn open_pairing_window(&self) -> Result<(), CoreError> {
        if !self.is_running() {
            return Err(CoreError::NotRunning);
        }
        self.send(Cmd::OpenWindow);
        Ok(())
    }

    /// Pair with the device in `uri` (we are the initiator), which the user scanned or pasted
    /// into our own UI. The link is checked here (syntax, not our own); progress and the result
    /// arrive as [`crate::PairingUpdate::Initiator`] with the returned handle. One attempt at a
    /// time.
    pub fn pair_from_uri(&self, uri: &str) -> Result<PairingHandle, CoreError> {
        if !self.is_running() {
            return Err(CoreError::NotRunning);
        }
        let own = self.shared.identity.public_key();
        match PairingUri::parse(uri) {
            Ok(u) if u.pk == own => return Err(CoreError::OwnLink),
            Ok(_) => {}
            Err(e) => return Err(CoreError::InvalidLink(e.kind())),
        }
        self.start_pairing(PairWith::Uri(Zeroizing::new(uri.to_owned())))
    }

    /// Show an 8-digit code (we are the responder, 02 §2.7): it arrives as
    /// [`crate::PairingUpdate::Code`], also each new one after a wrong attempt. While its window
    /// is open, our name is announced on the local network (06 §6.7). One window at a time, for
    /// a code or a link.
    pub fn open_pairing_code(&self) -> Result<(), CoreError> {
        if !self.is_running() {
            return Err(CoreError::NotRunning);
        }
        self.send(Cmd::OpenCode);
        Ok(())
    }

    /// Look for devices that show a code, while the user looks at the list: they arrive as
    /// [`crate::PairingUpdate::DeviceFound`] and `DeviceLost`. Turning it on again reports the
    /// known ones again. `stop()` turns it off.
    pub fn set_pairing_browsing(&self, on: bool) -> Result<(), CoreError> {
        if on && !self.is_running() {
            return Err(CoreError::NotRunning);
        }
        self.send(Cmd::BrowsePairing(on));
        Ok(())
    }

    /// Pair with the device at `addrs` (of a [`crate::PairingDevice`], or typed) that shows
    /// `code` (we are the initiator). Exactly one attempt with this code: it is used up after
    /// it. Events as for [`Core::pair_from_uri`].
    pub fn pair_from_code(
        &self,
        code: &str,
        addrs: Vec<SocketAddr>,
    ) -> Result<PairingHandle, CoreError> {
        if !self.is_running() {
            return Err(CoreError::NotRunning);
        }
        let code = PairingCode::parse(code).ok_or(CoreError::InvalidCode)?;
        if addrs.is_empty() {
            return Err(CoreError::InvalidAddress);
        }
        self.start_pairing(PairWith::Code(code, addrs))
    }

    fn start_pairing(&self, with: PairWith) -> Result<PairingHandle, CoreError> {
        if self
            .shared
            .pair_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(CoreError::PairingBusy);
        }
        let handle = PairingHandle(self.next_handle.fetch_add(1, Ordering::Relaxed));
        self.send(Cmd::Pair { handle, with });
        Ok(handle)
    }

    /// Close the pairing window and abort a running initiator attempt.
    pub fn cancel_pairing(&self) {
        self.send(Cmd::CancelPairing);
    }

    /// Remove a peer (02 §2.5): its pin goes first, then its state; a live session gets
    /// `Unpair`; our `disc_key` rotates. [`crate::CoreListener::on_peer_removed`] follows.
    /// Works while stopped too (the peer then simply fails the TLS handshake later).
    pub fn unpair(&self, peer: &DeviceId) -> Result<(), CoreError> {
        if !self.shared.table.contains(peer) {
            return Err(CoreError::UnknownPeer);
        }
        self.send(Cmd::Unpair(*peer));
        Ok(())
    }

    /// Change what this device sends to and accepts from `peer` (persisted; a live session
    /// gets a `CapabilityUpdate`).
    pub fn set_peer_grants(&self, peer: &DeviceId, grants: PeerGrants) -> Result<(), CoreError> {
        self.change_peer_grants(
            peer,
            PeerGrantsChange {
                send: Some(grants.send),
                recv: Some(grants.recv),
                send_sensitive: Some(grants.send_sensitive),
                recv_sensitive: Some(grants.recv_sensitive),
                files: None,
                browse: None,
            },
        )
    }

    /// [`Core::set_peer_grants`] for some of the grants. The core applies the change to what
    /// it has when its turn comes, so quick partial changes do not undo each other.
    pub fn change_peer_grants(
        &self,
        peer: &DeviceId,
        change: PeerGrantsChange,
    ) -> Result<(), CoreError> {
        if !self.shared.table.contains(peer) {
            return Err(CoreError::UnknownPeer);
        }
        self.send(Cmd::ChangeGrants(*peer, change));
        Ok(())
    }

    /// A local clipboard change. Checks what needs no engine state at once (05 §5.7: empty,
    /// own write, excluded, pairing URI, too large, sensitive without opt-in) and queues the
    /// rest; the engine checks everything again.
    pub fn submit_local_clip(&self, clip: LocalClip) -> SubmitResult {
        let data = clip.content.bytes();
        let max_image = self.shared.max_image_bytes.load(Ordering::Acquire);
        let image = match &clip.content {
            Content::Image { format, .. } => Some(*format),
            Content::Text(_) => None,
        };
        let max = if image.is_some() {
            max_image
        } else {
            DEFAULT_MAX_SEND_BYTES
        };
        let skip = if !self.is_running() {
            Some(SkipReason::NotRunning)
        } else if data.is_empty() {
            Some(SkipReason::Empty)
        } else if clip.own_write {
            Some(SkipReason::OwnWrite)
        } else if clip.excluded_from_remote {
            Some(SkipReason::Excluded)
        } else if image.is_some() && max_image == 0 {
            Some(SkipReason::ImagesOff)
        } else if image.is_some_and(|f| !f.matches(data)) {
            Some(SkipReason::NotAnImage)
        } else if image.is_none() && contains_pairing_uri(data) {
            Some(SkipReason::PairingUri)
        } else if data.len() as u64 > max {
            Some(SkipReason::TooLarge {
                size: data.len() as u64,
            })
        } else if clip.sensitivity != Sensitivity::Normal && !self.shared.table.any_send_sensitive()
        {
            Some(SkipReason::Sensitive)
        } else {
            None
        };
        match skip {
            Some(r) => SubmitResult::Skipped(r),
            None => {
                self.send(Cmd::Submit(clip));
                SubmitResult::Queued
            }
        }
    }

    /// Change [`CoreConfig::max_image_bytes`] (0: no images). Takes effect at once: connected
    /// peers get a `CapabilityUpdate`.
    pub fn set_max_image_bytes(&self, max: u64) {
        let max = max.min(MAX_IMAGE_BYTES_CEILING);
        self.shared.max_image_bytes.store(max, Ordering::Release);
        self.send(Cmd::SetMaxImageBytes(max));
    }

    /// The received items that wait until the user takes or discards them: at most one per
    /// device set to [`crate::RecvMode::Ask`], the oldest first. In memory only. They go
    /// when their device is removed or set to [`crate::RecvMode::Never`], or a newer one of that
    /// device replaces them, and sensitive ones when their time is over or the core stops.
    pub fn waiting_clips(&self) -> Vec<WaitingClip> {
        self.shared
            .waiting
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn check_waiting(&self, id: &ItemId) -> Result<(), CoreError> {
        let list = self
            .shared
            .waiting
            .read()
            .unwrap_or_else(|p| p.into_inner());
        if list.iter().any(|w| w.id == *id) {
            Ok(())
        } else {
            Err(CoreError::UnknownClip)
        }
    }

    /// The user wants a waiting item on the clipboard: it arrives through
    /// [`crate::CoreListener::on_remote_clip`]. If it goes between this check and the command's
    /// turn (a newer one replaces it), nothing arrives and the list change tells.
    pub fn take_clip(&self, id: ItemId) -> Result<(), CoreError> {
        self.check_waiting(&id)?;
        self.send(Cmd::TakeClip(id));
        Ok(())
    }

    /// The user does not want a waiting item. Its device is not told.
    pub fn discard_clip(&self, id: ItemId) -> Result<(), CoreError> {
        self.check_waiting(&id)?;
        self.send(Cmd::DiscardClip(id));
        Ok(())
    }

    /// Drop all waiting items: sync was paused by the user. Neither [`Core::stop`] nor silence
    /// ([`ListenPolicy`]) does it, as they may only mean another network.
    pub fn discard_waiting_clips(&self) {
        self.send(Cmd::DiscardWaitingClips);
    }

    /// Stop offering and serving the latest own items (with `only_sensitive`: only
    /// sensitive ones). Queued like [`Core::submit_local_clip`], so it covers every clip submitted
    /// before this call and none submitted after it.
    pub fn forget_own(&self, only_sensitive: bool) {
        self.send(Cmd::ForgetOwn(only_sensitive));
    }

    /// Send files to `peer` (11). Returns at once; the files are looked at, offered and read in the
    /// background, and [`crate::CoreListener::on_files`] tells what happens. To a peer that is not
    /// connected they go when it is, within 24 hours, as long as this process runs. At most 4
    /// transfers to one peer can be open.
    pub fn send_files(
        &self,
        peer: &DeviceId,
        files: Vec<Arc<dyn FileSource>>,
    ) -> Result<TransferId, CoreError> {
        if self.storage.is_none() {
            return Err(CoreError::FilesUnsupported);
        }
        if !self.shared.table.contains(peer) {
            return Err(CoreError::UnknownPeer);
        }
        if files.is_empty() || files.len() > MAX_SEND {
            return Err(CoreError::FileCount);
        }
        let id = TransferId(self.file_ids.fetch_add(1, Ordering::Relaxed));
        self.send(Cmd::SendFiles(id, *peer, files));
        Ok(id)
    }

    /// Answer a [`crate::FileEvent::Asked`]. An unknown or answered transfer is ignored.
    pub fn answer_files(&self, id: TransferId, accept: bool) {
        self.send(Cmd::AnswerFiles(id, accept));
    }

    /// Stop a transfer in either direction. Files that have arrived stay.
    pub fn cancel_files(&self, id: TransferId) {
        self.send(Cmd::CancelFiles(id));
    }

    /// The transfers that are not over.
    pub fn file_transfers(&self) -> Vec<FileTransfer> {
        self.shared
            .files
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Where received files go: the user's choice, else [`Core::default_file_folder`].
    pub fn file_folder(&self) -> Option<String> {
        self.shared
            .file_folder
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .or_else(|| self.default_file_folder())
    }

    /// The folder without a choice. `None` where files are not supported.
    pub fn default_file_folder(&self) -> Option<String> {
        self.default_folder.clone().filter(|f| !f.is_empty())
    }

    /// Change the folder for received files (`None`: the default). It must exist and files must be
    /// able to be made in it. Transfers that were accepted before keep theirs.
    pub fn set_file_folder(&self, folder: Option<String>) -> Result<(), CoreError> {
        let storage = self.storage.as_ref().ok_or(CoreError::FilesUnsupported)?;
        if let Some(f) = &folder {
            storage
                .open_folder(f)
                .and_then(|_| storage.check_writable(f))
                .map_err(CoreError::FileFolder)?;
        }
        *self
            .shared
            .file_folder
            .write()
            .unwrap_or_else(|p| p.into_inner()) = folder.clone();
        self.send(Cmd::SetFileFolder(folder));
        Ok(())
    }

    /// Share a folder (11 §11.8): the devices with [`PeerInfo::browse`] can look through it and copy
    /// files from it. What is stored is the place without symbolic links; show that to the user.
    pub fn share_folder(&self, folder: &str) -> Result<SharedFolder, ShareError> {
        let sharing = self.sharing.as_ref().ok_or(ShareError::Unsupported)?;
        let root = sharing.resolve(folder)?;
        let mut list = self
            .shared
            .shared
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if list.iter().any(|f| f.location == root.location) {
            return Err(ShareError::Already);
        }
        if list.len() >= MAX_SHARED_FOLDERS {
            return Err(ShareError::TooMany);
        }
        let id = std::iter::repeat_with(random_u32)
            .find(|id| *id != 0 && list.iter().all(|f| f.id != *id))
            .expect("endless");
        let folder = SharedFolder {
            id,
            name: shared_name(&root.name, &list),
            location: root.location,
            volume: root.volume,
        };
        list.push(folder.clone());
        drop(list);
        self.send(Cmd::Shared { removed: None });
        Ok(folder)
    }

    /// Stop sharing a folder. What a device is reading from it ends at once. False: no such folder.
    pub fn unshare_folder(&self, id: u32) -> bool {
        let mut list = self
            .shared
            .shared
            .write()
            .unwrap_or_else(|p| p.into_inner());
        let before = list.len();
        list.retain(|f| f.id != id);
        let found = list.len() != before;
        drop(list);
        if found {
            self.send(Cmd::Shared { removed: Some(id) });
        }
        found
    }

    /// The folders this device shares.
    pub fn shared_folders(&self) -> Vec<SharedFolder> {
        self.shared.shared()
    }

    /// Can the shared folder `id` be looked into now? It may be gone, or on a disk that was exchanged.
    /// Looks at the disk: not for the main thread, and it may take long.
    pub fn folder_available(&self, id: u32) -> bool {
        let folder = self.shared.shared().into_iter().find(|f| f.id == id);
        match (&self.sharing, folder) {
            (Some(s), Some(f)) => s.available(&f.location, f.volume),
            _ => false,
        }
    }

    /// Look into the shared folders of `peer`. `folder` 0: the list of them, `path` is empty; else the
    /// [`crate::ListingEntry::id`] from that list, and `path` the names below it. Returns at once; the
    /// answer arrives as [`crate::CoreListener::on_browsed`].
    pub fn browse(
        &self,
        peer: &DeviceId,
        folder: u32,
        path: Vec<String>,
    ) -> Result<BrowseId, CoreError> {
        let rt = self.rt.as_ref().ok_or(CoreError::NotRunning)?;
        if !self.shared.table.contains(peer) {
            return Err(CoreError::UnknownPeer);
        }
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        let transport = self
            .shared
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let request = FsRequest {
            folder,
            path,
            read: false,
            offset: 0,
        };
        let (peer, events, running) = (*peer, self.events.clone(), self.browsing.clone());
        // Locked until the handle is in the list, so that the task cannot end before that.
        let mut list = self.browsing.lock().unwrap_or_else(|p| p.into_inner());
        let task = rt.spawn(async move {
            let result = match transport {
                _ if !fs_request(&request) => Err(BrowseError::NotAvailable),
                Some(t) => t
                    .list_shared(peer, &request)
                    .await
                    .map(Listing::from)
                    .map_err(BrowseError::from),
                None => Err(BrowseError::Unreachable),
            };
            let mut list = running.lock().unwrap_or_else(|p| p.into_inner());
            if list.remove(&id).is_some() {
                events.send(Dispatch::Browsed(BrowseId(id), result));
            }
        });
        list.insert(id, task.abort_handle());
        Ok(BrowseId(id))
    }

    /// Give up on a [`Core::browse`]: no answer arrives any more.
    pub fn cancel_browse(&self, id: BrowseId) {
        let mut list = self.browsing.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(task) = list.remove(&id.0) {
            task.abort();
        }
    }

    /// Copy files from a shared folder of `peer`: `folder` and `path` as in [`Core::browse`], and the names and
    /// sizes as listed. It is an incoming transfer like any other ([`Core::file_transfers`],
    /// [`Core::cancel_files`]): stored in the same folder, and an interrupted one goes on for 24 hours.
    pub fn copy_files(
        &self,
        peer: &DeviceId,
        folder: u32,
        path: Vec<String>,
        files: Vec<(String, u64)>,
    ) -> Result<TransferId, CoreError> {
        if self.storage.is_none() {
            return Err(CoreError::FilesUnsupported);
        }
        if !self.shared.table.contains(peer) {
            return Err(CoreError::UnknownPeer);
        }
        if files.is_empty() || files.len() > MAX_SEND {
            return Err(CoreError::FileCount);
        }
        let mut request = FsRequest {
            folder,
            path,
            read: true,
            offset: 0,
        };
        for (name, size) in &files {
            request.path.push(name.clone());
            if folder == 0 || !fs_request(&request) || *size > MAX_FILE_SIZE {
                return Err(CoreError::InvalidSetting("not a file in a shared folder"));
            }
            request.path.pop();
        }
        let id = TransferId(self.file_ids.fetch_add(1, Ordering::Relaxed));
        let from = CopyFrom {
            folder,
            path: request.path,
        };
        self.send(Cmd::CopyFiles(id, *peer, from, files));
        Ok(id)
    }

    /// A discovery observation from the platform ([`crate::DiscoveryMode::External`]).
    pub fn on_discovery(&self, event: PlatformDiscoveryEvent) {
        self.send(Cmd::Discovery(event));
    }

    /// A network change from the platform: re-read interfaces, reset reconnect backoff,
    /// re-announce (or rebind, on Android).
    pub fn on_network(&self, event: NetworkEvent) {
        self.send(Cmd::Network(event));
    }

    /// Add a user-entered address (`ip:port`, `[ipv6]:port` or `host:port`) for `peer`, or for
    /// any peer with `None`. Host names are resolved in the background. Loopback is allowed
    /// here (development on one host).
    pub fn add_manual_address(&self, peer: Option<DeviceId>, addr: &str) -> Result<(), CoreError> {
        if let Some(p) = &peer
            && !self.shared.table.contains(p)
        {
            return Err(CoreError::UnknownPeer);
        }
        let parsed = ManualAddress::parse(addr).map_err(|_| CoreError::InvalidAddress)?;
        if let ManualAddress::Ip(a) = &parsed {
            let extra = self.shared.settings().extra_local_prefixes;
            if !nibble_crypto::is_local_scope(a.ip(), &[], &extra)
                && !is_on_link(&*self.hooks, a.ip())
            {
                return Err(CoreError::InvalidAddress);
            }
        }
        self.send(Cmd::ManualAddress { peer, addr: parsed });
        Ok(())
    }

    /// Change the keep-alive interval (03 §3.2: 25 s, or 240 s with the phone screen off).
    pub fn set_keep_alive(&self, interval: Duration) {
        self.send(Cmd::KeepAlive(interval));
    }

    /// Sessions, counters, transport statistics and recent errors. Never content.
    pub fn diagnostics(&self) -> Diagnostics {
        let st = self.shared.status();
        let transport = self
            .shared
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|t| t.stats())
            .unwrap_or_default();
        Diagnostics {
            running: st.running,
            local_addr: st.local_addr,
            per_install_port: st.per_install_port,
            tcp_listening: st.tcp_listening,
            sessions: st.sessions.values().cloned().collect(),
            transport,
            peers: st.counters.into_iter().collect(),
            local_items: st.local_items,
            pin_failures: st.pin_failures,
            last_errors: st.last_errors,
            discovery_backend: if st.discovery_backend.is_empty() {
                "none".to_owned()
            } else {
                st.discovery_backend.to_owned()
            },
        }
    }
}

fn random_u32() -> u32 {
    let [a, b, c, d, ..] = nibble_crypto::random_id();
    u32::from_be_bytes([a, b, c, d])
}

fn is_on_link(hooks: &dyn PlatformHooks, ip: std::net::IpAddr) -> bool {
    crate::actor::on_link_prefixes(hooks, None, None)
        .iter()
        .any(|p| p.contains(ip))
}

impl Drop for Core {
    /// Never blocks: the actor is told to stop and the runtime is shut down in the background.
    fn drop(&mut self) {
        let _ = self.cmd.send(Cmd::Stop { done: None });
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

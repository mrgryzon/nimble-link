// SPDX-License-Identifier: GPL-3.0-or-later
//! The actor: one task that owns all mutable state (sync engine, address cache, sessions,
//! discovery, our `disc_key`s) and processes commands and events strictly in order.
//!
//! "Where to sync" ([`ListenPolicy`]) is applied in [`Actor::apply`]: a silent core keeps no
//! transport (and no pairing service); discovery then only browses, or does not run at all.
//!
//! It never awaits the network: sends go to one queue task per peer (so messages to a peer keep
//! their order), and longer operations (unpair, opening a pairing window, host-name lookups,
//! initiator attempts) run in spawned tasks that report back as [`Internal`] messages. The only
//! awaits are the transport's start and shutdown, during which transport events are drained.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::pending;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use nibble_crypto::{
    DeviceId, DiscKey, DiscTag, IpPrefix, PairingCode, PublicKey, SharedPins, current_epoch,
};
use nibble_discovery::{
    AddressCache, Advertisement, DiscoveryBackend, DiscoveryError, DiscoveryEvent, EventSink,
    ExternalFeed, MAX_ANNOUNCED_ADDRS, ManualAddress, PairingAdvertisement, PairingDevice,
    PeerDiscKeys,
};
use nibble_proto::v1::{
    Capability, ClipOffer, ClipRequest, DeviceInfoUpdate, DeviceKind, DiscoveryKeyUpdate,
    ErrorCode, envelope,
};
use nibble_sync::policy::{CAP_CLIP_PULL, ClipImageParams, ClipTextParams};
use nibble_sync::{Engine, Event as SyncEvent, ImageFormat, Output, PeerPolicy, SessionCaps, Time};
use nibble_transport::caps::{CAP_FILE_BROWSE, CAP_FILE_PUSH};
use nibble_transport::{
    BindAddr, BindConfig, CloseCode, EffectiveCaps, LocalInfo, PullExpect, PullResult, SendError,
    SessionEnd, SessionInfo, Transport, TransportEvent, socket::Bound,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::api::{
    ClearClip, Content, CoreConfig, CoreStatus, DiagnosticEvent, DiscoveryMode, ItemId,
    ListenPolicy, LocalClip, NetworkEvent, PairingHandle, PairingUpdate, PeerCounters,
    PeerGrantsChange, PlatformDiscoveryEvent, RemoteClip, RemovalReason, SessionDiag, Settings,
    WaitingClip,
};
use crate::events::{Dispatch, EventTx, HookControl, Log};
use crate::files::records::{CopyFrom, Leftover, Records};
use crate::files::state::{Files, Now, Out, Received};
use crate::files::{
    FileAccess, FileError, FileFailure, FileInfo, FileSource, FileStorage, TransferId, jobs,
};
use crate::pairing::{
    self, InitiatorEvent, LockoutMemory, PairFailure, PairingEvent, PairingService, PeerPaired,
    PeerSink, ResponderEvent, StoreError,
};
use crate::platform::PlatformHooks;
use crate::runtime::{CryptoHasher, Shared, StatusSnap, crypto_id, now_unix, sync_id};
use crate::share::serve::Sharing;
use crate::store::{Disk, PeerTable, StateFile, keys, truncate_name};

/// How often the engine is ticked (05: "every few hundred ms while anything is pending").
const ENGINE_TICK: Duration = Duration::from_millis(250);
/// `DiscoveryKeyUpdate` processed at most this often per peer (07 §7.1).
const DISC_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// `DeviceInfoUpdate` processed at most this often per peer (04 §4.3).
const INFO_UPDATE_INTERVAL: Duration = Duration::from_secs(10);
/// Kept in diagnostics.
const MAX_LAST_ERRORS: usize = 16;
/// First retry of a removal that could not be written (SR2-06), then every [`REMOVAL_RETRY`].
const REMOVAL_FIRST_RETRY: Duration = Duration::from_secs(1);
const REMOVAL_RETRY: Duration = Duration::from_secs(30);

/// Devices that show a code, kept at most: more than one is rare, more than this is an attack.
const MAX_FOUND: usize = 32;

/// What the user gave us to pair with.
pub(crate) enum PairWith {
    Uri(Zeroizing<String>),
    Code(PairingCode, Vec<SocketAddr>),
}

/// Commands from the [`crate::Core`] handle.
pub(crate) enum Cmd {
    Start,
    Stop {
        done: Option<std::sync::mpsc::Sender<()>>,
    },
    /// Answered once every command before it is handled.
    Flush {
        done: std::sync::mpsc::Sender<()>,
    },
    OpenWindow,
    Pair {
        handle: PairingHandle,
        with: PairWith,
    },
    OpenCode,
    BrowsePairing(bool),
    CancelPairing,
    Unpair(DeviceId),
    ChangeGrants(DeviceId, PeerGrantsChange),
    Submit(LocalClip),
    ForgetOwn(bool),
    TakeClip(ItemId),
    DiscardClip(ItemId),
    DiscardWaitingClips,
    Discovery(PlatformDiscoveryEvent),
    Network(NetworkEvent),
    ManualAddress {
        peer: Option<DeviceId>,
        addr: ManualAddress,
    },
    SetSettings(Settings),
    SetMaxImageBytes(u64),
    SendFiles(TransferId, DeviceId, Vec<Arc<dyn FileSource>>),
    AnswerFiles(TransferId, bool),
    CancelFiles(TransferId),
    SetFileFolder(Option<String>),
    CopyFiles(TransferId, DeviceId, CopyFrom, Vec<(String, u64)>),
    /// The shared folders changed; this one is not shared any more.
    Shared {
        removed: Option<u32>,
    },
    SetListenPolicy(ListenPolicy),
    KeepAlive(Duration),
}

/// Reports from spawned tasks and the pairing sink.
enum Internal {
    Paired(Box<PeerPaired>),
    PullStartFailed {
        peer: DeviceId,
        transfer_id: u64,
    },
    PairDone(PairingHandle, Result<Box<pairing::PairedInfo>, PairFailure>),
    /// The update that shows the link or code.
    Window(Result<PairingUpdate, pairing::OpenError>),
    Resolved {
        peer: Option<DeviceId>,
        addrs: Vec<SocketAddr>,
    },
    Files(FileReport),
}

/// Reports of the tasks that work on files.
enum FileReport {
    Inspected(TransferId, Vec<Result<FileInfo, FileError>>),
    Received {
        peer: DeviceId,
        id: TransferId,
        index: usize,
        end: Received,
    },
    NotServed(TransferId, usize, FileFailure),
    Deleted(Vec<Leftover>),
    NotSaved(String),
}

/// What the actor needs for files.
pub(crate) struct FileParts {
    pub files: Files,
    pub records: Arc<Records>,
    pub storage: Option<Arc<dyn FileStorage>>,
    /// Those who look into our folders.
    pub sharing: Sharing,
}

/// Work for a peer's send queue.
enum Outbound {
    Send(envelope::Body),
    Pull(ClipRequest, PullExpect),
    CancelPull(u64),
    Serve(u64, Bytes),
}

/// Our own discovery keys (06 §6.5): after a rotation `current` is announced to peers at once,
/// but advertised only from `epoch_start`; until then `prev` is still advertised.
#[derive(Debug, Clone)]
pub(crate) struct OwnDisc {
    pub current: DiscKey,
    pub prev: Option<DiscKey>,
    pub epoch_start: u64,
}

impl OwnDisc {
    fn advertised(&self, epoch: u64) -> &DiscKey {
        match &self.prev {
            Some(p) if epoch < self.epoch_start => p,
            _ => &self.current,
        }
    }
}

enum Disc {
    None,
    #[cfg(feature = "mdns")]
    Mdns(Box<nibble_discovery::MdnsBackend>),
    #[cfg(feature = "avahi")]
    Avahi(Box<nibble_discovery::AvahiBackend>),
    External(Box<ExternalFeed>),
}

impl Disc {
    /// Name shown in the diagnostics.
    fn name(&self) -> &'static str {
        match self {
            Disc::None => "none",
            #[cfg(feature = "mdns")]
            Disc::Mdns(_) => "mdns-sd",
            #[cfg(feature = "avahi")]
            Disc::Avahi(_) => "avahi",
            Disc::External(_) => "external",
        }
    }

    fn backend(&mut self) -> Option<&mut dyn DiscoveryBackend> {
        match self {
            Disc::None => None,
            #[cfg(feature = "mdns")]
            Disc::Mdns(b) => Some(&mut **b),
            #[cfg(feature = "avahi")]
            Disc::Avahi(b) => Some(&mut **b),
            Disc::External(f) => Some(&mut **f),
        }
    }
}

/// What exists while the core is on the network (not silent).
struct Live {
    transport: Transport,
    t_rx: mpsc::Receiver<TransportEvent>,
    pairing: PairingService,
    p_rx: mpsc::UnboundedReceiver<PairingEvent>,
    port: u16,
    bind_ip: Option<IpAddr>,
    /// The interfaces it is restricted to ([`PlatformHooks::chosen_interfaces`]).
    only: Option<Vec<String>>,
}

/// Discovery: advertises and browses while live, only browses while waiting for a paired device.
struct Finder {
    disc: Disc,
    d_rx: mpsc::UnboundedReceiver<DiscoveryEvent>,
    only: Option<Vec<String>>,
    /// Looks for paired devices; else it is only there for the list of devices with a code.
    browsing: bool,
    /// Fills the list of devices with a code.
    listing: bool,
}

/// What transport and discovery should do now ([`Actor::apply`]).
#[derive(Debug, PartialEq, Eq)]
struct Wanted {
    open: bool,
    /// Silent, but looking for paired devices.
    browse: bool,
    /// The interfaces for both of these.
    only: Option<Vec<String>>,
    /// The list of devices with a code needs a finder of its own ([`Actor::looker`]).
    apart: bool,
}

fn wanted(
    policy: ListenPolicy,
    seen: bool,
    pairing: bool,
    chosen: Option<Vec<String>>,
    own_discovery: bool,
) -> Wanted {
    let reachable = pairing || chosen.as_ref().is_none_or(|o| !o.is_empty());
    let open = pairing
        || reachable
            && match policy {
                ListenPolicy::Open => true,
                ListenPolicy::OpenWhenSeen => seen,
                ListenPolicy::Silent => false,
            };
    Wanted {
        open,
        browse: !open && reachable && policy == ListenPolicy::OpenWhenSeen,
        apart: own_discovery && chosen.is_some(),
        // Whom to pair with may be on another network than the chosen ones.
        only: if pairing { None } else { chosen },
    }
}

struct LiveSession {
    diag: SessionDiag,
    local_caps: Vec<Capability>,
    peer_caps: Vec<Capability>,
    limits: nibble_proto::validate::EffectiveLimits,
}

impl LiveSession {
    /// [`PeerInfo::may_browse`], by the capabilities of now.
    fn may_browse(&self) -> Option<bool> {
        let knows = self.peer_caps.iter().any(|c| c.name == CAP_FILE_BROWSE);
        knows.then(|| can_look(&self.local_caps, &self.peer_caps))
    }
}

/// The `PeerSink` of pairing: persist, pin, then tell the actor (02 §2.4).
struct Sink {
    table: Arc<PeerTable>,
    pins: Arc<SharedPins>,
    own: PublicKey,
    internal: mpsc::UnboundedSender<Internal>,
}

impl PeerSink for Sink {
    fn store(&self, peer: &PeerPaired) -> Result<(), StoreError> {
        if peer.pk == self.own {
            return Err(StoreError("own key".into()));
        }
        self.table
            .store_paired(peer, now_unix())
            .map_err(StoreError)?;
        // Trust is added only here, by a completed pairing (02 §2.6).
        self.pins.insert(peer.pk);
        let _ = self.internal.send(Internal::Paired(Box::new(peer.clone())));
        Ok(())
    }
}

/// The device kind in an announcement (06 §6.7).
fn kind_word(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Phone => "phone",
        DeviceKind::Tablet => "tablet",
        DeviceKind::Desktop => "desktop",
        DeviceKind::Laptop => "laptop",
        DeviceKind::Unspecified => "",
    }
}

/// The caps we advertise to a peer after applying its grants (08 §8.2).
fn caps_for(
    grants: &PeerPolicy,
    max_image_bytes: u64,
    files: Option<FileAccess>,
    browse: Option<bool>,
) -> Vec<Capability> {
    let mut v = Vec::new();
    if let Some(share) = browse {
        // "0" says nothing about whether there are shared folders (11 §11.8).
        let share = if share { "1" } else { "0" };
        v.push(Capability {
            name: CAP_FILE_BROWSE.to_owned(),
            version: 1,
            params: [("share".to_owned(), share.to_owned())]
                .into_iter()
                .collect(),
        });
    }
    if let Some(access) = files {
        let dir = if access == FileAccess::Off {
            "send"
        } else {
            "both"
        };
        v.push(Capability {
            name: CAP_FILE_PUSH.to_owned(),
            version: 1,
            params: [("dir".to_owned(), dir.to_owned())].into_iter().collect(),
        });
    }
    if let Some(cap) = grants.advertised().and_then(|p| p.to_capability()) {
        v.push(cap);
    }
    if max_image_bytes > 0
        && let Some(dir) = grants.advertised()
        && let Some(cap) = (ClipImageParams {
            dir,
            max: max_image_bytes,
        })
        .to_capability()
    {
        v.push(cap);
    }
    v.push(Capability {
        name: CAP_CLIP_PULL.to_owned(),
        version: 1,
        params: Default::default(),
    });
    v
}

fn session_caps(local: &[Capability], remote: &[Capability]) -> SessionCaps {
    let has_pull = |c: &[Capability]| c.iter().any(|x| x.name == CAP_CLIP_PULL);
    SessionCaps::negotiate(
        ClipTextParams::from_capabilities(local).as_ref(),
        ClipTextParams::from_capabilities(remote).as_ref(),
        has_pull(local),
        has_pull(remote),
    )
    .with_images(
        ClipImageParams::from_capabilities(local).as_ref(),
        ClipImageParams::from_capabilities(remote).as_ref(),
    )
}

/// `(we may offer files, the peer may)` in this session.
fn file_dirs(local: &[Capability], remote: &[Capability]) -> (bool, bool) {
    EffectiveCaps::negotiate(local, remote).files()
}

/// We may look into its shared folders in this session.
fn can_look(local: &[Capability], remote: &[Capability]) -> bool {
    EffectiveCaps::negotiate(local, remote).browse().0
}

/// Tell `peer` that its `FileRequest` is not served. It waits for this, so a full `Error` budget
/// (10 per second) only delays it.
async fn refuse_file(t: Transport, peer: DeviceId, msg_id: u64, code: ErrorCode) {
    let error = envelope::Body::Error(nibble_proto::v1::Error {
        code: code as i32,
        ref_msg_id: msg_id,
        detail: String::new(),
    });
    while let Err(SendError::RateLimited) = t.send(peer, error.clone()).await {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn recv_opt<T>(rx: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => pending().await,
    }
}

async fn recv_opt_u<T>(rx: Option<&mut mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => pending().await,
    }
}

/// One peer's send queue: transport calls in order, never blocking the actor.
async fn peer_queue(
    t: Transport,
    peer: DeviceId,
    mut rx: mpsc::UnboundedReceiver<Outbound>,
    internal: mpsc::UnboundedSender<Internal>,
    log: Log,
) {
    while let Some(op) = rx.recv().await {
        match op {
            Outbound::Send(body) => {
                if let Err(e) = t.send(peer, body).await {
                    log.debug(format!("send to peer {peer} failed: {e}"));
                }
            }
            Outbound::Pull(req, expect) => {
                let transfer_id = req.transfer_id;
                if let Err(e) = t.pull(peer, req, expect).await {
                    log.debug(format!("pull {transfer_id} from peer {peer} failed: {e}"));
                    let _ = internal.send(Internal::PullStartFailed { peer, transfer_id });
                }
            }
            Outbound::CancelPull(tid) => t.cancel_pull(peer, tid),
            Outbound::Serve(tid, data) => {
                let size = data.len();
                if let Err(e) = t.serve_pull(peer, tid, data).await {
                    log.debug(format!(
                        "serving pull {tid} ({size} bytes) to peer {peer} failed: {e}"
                    ));
                }
            }
        }
    }
}

/// The interface addresses that count as local: the platform's list
/// ([`PlatformHooks::local_interfaces`]) or, without one, every OS interface.
pub(crate) fn local_interfaces(hooks: &dyn PlatformHooks) -> Vec<(IpAddr, u8)> {
    match hooks.local_interfaces() {
        Some(v) => v.into_iter().map(|i| (i.ip, i.prefix_len)).collect(),
        None => nibble_transport::scope::system_interfaces().unwrap_or_default(),
    }
}

/// The platform's list, restricted to the interfaces named in `only`.
fn platform_interfaces(
    hooks: &dyn PlatformHooks,
    only: Option<&[String]>,
) -> Option<Vec<(IpAddr, u8)>> {
    hooks.local_interfaces().map(|v| {
        v.into_iter()
            .filter(|i| only.is_none_or(|o| o.contains(&i.name)))
            .map(|i| (i.ip, i.prefix_len))
            .collect()
    })
}

/// The on-link prefixes of the local interfaces (only those named in `only`, and only the one
/// carrying `bound`, if given).
pub(crate) fn on_link_prefixes(
    hooks: &dyn PlatformHooks,
    only: Option<&[String]>,
    bound: Option<IpAddr>,
) -> Vec<IpPrefix> {
    let ifaces = platform_interfaces(hooks, only).unwrap_or_else(|| local_interfaces(hooks));
    nibble_transport::scope::on_link_prefixes_of(&ifaces, bound)
}

/// The transport's view of [`PlatformHooks::local_interfaces`].
fn interface_source(
    hooks: Arc<dyn PlatformHooks>,
    only: Option<Vec<String>>,
) -> nibble_transport::scope::InterfaceSource {
    Arc::new(move || platform_interfaces(&*hooks, only.as_deref()))
}

/// Which network(s) we are on, for [`ListenPolicy::OpenWhenSeen`]: interfaces and prefixes, not
/// addresses, so a renewed lease changes nothing.
fn network_signature(hooks: &dyn PlatformHooks) -> Vec<(String, String)> {
    let ifaces: Vec<(String, IpAddr, u8)> = match hooks.local_interfaces() {
        Some(v) => v
            .into_iter()
            .map(|i| (i.name, i.ip, i.prefix_len))
            .collect(),
        None => nibble_transport::scope::system_interfaces()
            .unwrap_or_default()
            .into_iter()
            .map(|(ip, len)| (String::new(), ip, len))
            .collect(),
    };
    let mut v: Vec<(String, String)> = ifaces
        .into_iter()
        .filter(|(_, ip, _)| !ip.is_loopback())
        .filter_map(|(name, ip, len)| Some((name, IpPrefix::new(ip, len)?.to_string())))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The local-scope addresses to put in a pairing URI (02 §2.1), IPv4 first.
fn listening_addrs(
    hooks: &dyn PlatformHooks,
    bind_ip: Option<IpAddr>,
    port: u16,
    extra: &[IpPrefix],
    loopback: bool,
) -> Vec<SocketAddr> {
    if let Some(ip) = bind_ip {
        return vec![SocketAddr::new(ip, port)];
    }
    select_listening_addrs(&local_interfaces(hooks), port, extra, loopback)
}

/// [`listening_addrs`] for given interface addresses `(ip, prefix length)`. An address is
/// offered if it is local scope with the on-link prefixes of these interfaces (03 §3.1, as the
/// receive filter judges it; SR2-12), so an on-link global IPv6 address is offered. Host
/// prefixes (`/32`, `/128`) say nothing about the link and do not count. Loopback and IPv6
/// link-local addresses are never offered.
fn select_listening_addrs(
    ifaces: &[(IpAddr, u8)],
    port: u16,
    extra: &[IpPrefix],
    loopback: bool,
) -> Vec<SocketAddr> {
    let on_link: Vec<IpPrefix> = ifaces
        .iter()
        .filter(|(ip, len)| {
            let host = if ip.is_ipv4() { 32 } else { 128 };
            *len < host
        })
        .filter_map(|(ip, len)| IpPrefix::new(*ip, *len))
        .collect();
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for (ip, _) in ifaces {
        let ip = *ip;
        if ip.is_loopback() || !nibble_crypto::is_local_scope(ip, &on_link, extra) {
            continue;
        }
        let a = SocketAddr::new(ip, port);
        if v4.contains(&a) || v6.contains(&a) {
            continue;
        }
        match ip {
            IpAddr::V4(_) => v4.push(a),
            IpAddr::V6(v) if !v.is_unicast_link_local() => v6.push(a),
            IpAddr::V6(_) => {}
        }
    }
    v4.extend(v6);
    if v4.is_empty() && loopback {
        v4.push(SocketAddr::new(IpAddr::from([127, 0, 0, 1]), port));
    }
    v4
}

pub(crate) struct Actor {
    cfg: CoreConfig,
    shared: Arc<Shared>,
    disk: Arc<Disk>,
    state: StateFile,
    disc: OwnDisc,
    cache: AddressCache,
    cache_dirty: bool,
    engine: Engine<CryptoHasher>,
    files: FileParts,
    pins: Arc<SharedPins>,
    hooks: Arc<dyn PlatformHooks>,
    ev: EventTx,
    log: Log,
    cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    base: Instant,
    /// Between `start` and `stop`, on the network or silent.
    started: bool,
    live: Option<Live>,
    finder: Option<Finder>,
    /// Looks for devices with a code on every network while `finder` and the transport are
    /// restricted to the chosen ones. It knows no paired device, announces nothing, and what it
    /// finds only goes on the list. Not with [`DiscoveryMode::External`], where the platform
    /// looks for both kinds separately.
    looker: Option<Finder>,
    /// [`ListenPolicy::OpenWhenSeen`]: a paired device was seen on this network.
    seen: bool,
    network: Vec<(String, String)>,
    reported_silent: bool,
    /// A pairing in progress keeps us on the network: windows asked for but not yet open, the
    /// open window, an initiator about to start, and a moment after either ends (so the last
    /// message still arrives).
    window_pending: u32,
    window_id: Option<u64>,
    dialing: bool,
    hold_until: Option<Instant>,
    lockout: LockoutMemory,
    /// The instance name we announce while our window with a code is open (06 §6.7).
    code_instance: Option<DiscTag>,
    /// The user looks at the list of devices that show a code, and what is on it.
    listing: bool,
    found: Vec<PairingDevice>,
    sessions: HashMap<DeviceId, LiveSession>,
    queues: HashMap<DeviceId, mpsc::UnboundedSender<Outbound>>,
    counters: HashMap<DeviceId, PeerCounters>,
    local_items: u64,
    pin_failures: u64,
    last_errors: VecDeque<String>,
    disc_update_at: HashMap<DeviceId, Instant>,
    /// The latest `DiscoveryKeyUpdate` that arrived within 1 s of the previous one: processed
    /// when the second has passed (still ≤ 1/s, and a rotation right after the session-start
    /// update is not lost).
    disc_update_pending: HashMap<DeviceId, (u64, DiscoveryKeyUpdate)>,
    info_update_at: HashMap<DeviceId, Instant>,
    pairing_task: Option<(PairingHandle, JoinHandle<()>)>,
    last_epoch: u64,
    last_slow_tick: Instant,
    status_dirty: bool,
    /// When to retry writing removals that did not reach `peers.json` (SR2-06).
    removal_retry_at: Option<Instant>,
    /// Peers already reported with [`DiagnosticEvent::UnpairNotPersisted`].
    removal_reported: HashSet<DeviceId>,
    /// What is shared, or with whom, is not on disk yet: written again until it is, so that a restart
    /// does not share again what the user turned off.
    sharing_unsaved: bool,
}

/// Context of the input that produced engine outputs.
#[derive(Clone, Copy, Default)]
struct Ctx<'a> {
    msg_id: u64,
    offer: Option<&'a ClipOffer>,
}

impl Actor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cfg: CoreConfig,
        shared: Arc<Shared>,
        disk: Arc<Disk>,
        state: StateFile,
        disc: OwnDisc,
        cache: AddressCache,
        engine: Engine<CryptoHasher>,
        files: FileParts,
        pins: Arc<SharedPins>,
        hooks: Arc<dyn PlatformHooks>,
        ev: EventTx,
        log: Log,
        cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            cfg,
            shared,
            disk,
            state,
            disc,
            cache,
            cache_dirty: false,
            engine,
            files,
            pins,
            hooks,
            ev,
            log,
            cmd_rx,
            internal_tx,
            internal_rx,
            base: Instant::now(),
            started: false,
            live: None,
            finder: None,
            looker: None,
            seen: false,
            network: Vec::new(),
            reported_silent: false,
            window_pending: 0,
            window_id: None,
            dialing: false,
            hold_until: None,
            sessions: HashMap::new(),
            queues: HashMap::new(),
            counters: HashMap::new(),
            local_items: 0,
            pin_failures: 0,
            last_errors: VecDeque::new(),
            disc_update_at: HashMap::new(),
            disc_update_pending: HashMap::new(),
            info_update_at: HashMap::new(),
            pairing_task: None,
            lockout: LockoutMemory::default(),
            code_instance: None,
            listing: false,
            found: Vec::new(),
            last_epoch: current_epoch(),
            last_slow_tick: Instant::now(),
            status_dirty: true,
            removal_retry_at: None,
            removal_reported: HashSet::new(),
            sharing_unsaved: false,
        }
    }

    fn time(&self) -> Time {
        Time {
            wall_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            mono_ms: self.base.elapsed().as_millis() as u64,
        }
    }

    pub(crate) async fn run(mut self) {
        let mut tick = tokio::time::interval(ENGINE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            enum Ev {
                Cmd(Cmd),
                Internal(Internal),
                Transport(TransportEvent),
                Pairing(PairingEvent),
                Discovery(DiscoveryEvent),
                Looker(DiscoveryEvent),
                Tick,
                Exit,
            }
            let ev = {
                let Actor {
                    live,
                    finder,
                    looker,
                    cmd_rx,
                    internal_rx,
                    ..
                } = &mut self;
                let (t, p) = match live.as_mut() {
                    Some(l) => (Some(&mut l.t_rx), Some(&mut l.p_rx)),
                    None => (None, None),
                };
                let d = finder.as_mut().map(|f| &mut f.d_rx);
                let l = looker.as_mut().map(|f| &mut f.d_rx);
                tokio::select! {
                    c = cmd_rx.recv() => c.map_or(Ev::Exit, Ev::Cmd),
                    Some(i) = internal_rx.recv() => Ev::Internal(i),
                    Some(e) = recv_opt(t) => Ev::Transport(e),
                    Some(e) = recv_opt_u(p) => Ev::Pairing(e),
                    Some(e) = recv_opt_u(d) => Ev::Discovery(e),
                    Some(e) = recv_opt_u(l) => Ev::Looker(e),
                    _ = tick.tick() => Ev::Tick,
                }
            };
            match ev {
                Ev::Exit => {
                    self.stop().await;
                    self.retry_removals();
                    break;
                }
                Ev::Cmd(c) => self.on_cmd(c).await,
                Ev::Internal(i) => self.on_internal(i),
                Ev::Transport(e) => self.on_transport(e),
                Ev::Pairing(e) => self.on_pairing(e),
                Ev::Discovery(e) => self.on_discovery(e).await,
                Ev::Looker(e) => self.on_looker(e),
                Ev::Tick => {
                    self.on_tick();
                    self.apply().await;
                }
            }
            if self.status_dirty {
                self.publish();
            }
        }
    }

    // ----- helpers -----

    fn note_error(&mut self, msg: String) {
        self.note(crate::api::LogLevel::Warn, msg);
    }

    fn note_tcp(&mut self, bound: &Bound) {
        if !bound.tcp {
            self.note_error(format!(
                "TCP port {} is in use: devices on networks that block UDP cannot connect to this one",
                bound.local.port()
            ));
        }
    }

    fn note(&mut self, level: crate::api::LogLevel, msg: String) {
        self.log.log(level, msg.clone());
        if self.last_errors.len() == MAX_LAST_ERRORS {
            self.last_errors.pop_front();
        }
        self.last_errors.push_back(msg);
        self.status_dirty = true;
    }

    fn storage_problem(&mut self, problem: String) {
        // Record and publish first, so `diagnostics()` has it when the event arrives.
        self.note_error(format!("storage: {problem}"));
        self.publish();
        self.ev
            .send(Dispatch::Diag(DiagnosticEvent::Storage { problem }));
    }

    /// Sends an event to the listener, publishing the status snapshot first if it changed, so a
    /// listener that queries the core while handling the event sees the same state (ADR 0011 #57).
    fn emit(&mut self, d: Dispatch) {
        if self.status_dirty {
            self.publish();
        }
        self.ev.send(d);
    }

    fn publish(&mut self) {
        self.status_dirty = false;
        let bound = self.live.as_ref().map(|l| l.transport.bound());
        let snap = StatusSnap {
            running: self.started,
            local_addr: bound.map(|b| b.local),
            per_install_port: bound.is_some_and(|b| b.preferred_port),
            tcp_listening: bound.is_some_and(|b| b.tcp),
            sessions: self
                .sessions
                .iter()
                .map(|(k, s)| (*k, s.diag.clone()))
                .collect(),
            may_browse: self
                .sessions
                .iter()
                .filter_map(|(k, s)| Some((*k, s.may_browse()?)))
                .collect(),
            counters: self.counters.iter().map(|(k, c)| (*k, *c)).collect(),
            local_items: self.local_items,
            pin_failures: self.pin_failures,
            last_errors: self.last_errors.iter().cloned().collect(),
            discovery_backend: self
                .finder
                .as_ref()
                .or(self.looker.as_ref())
                .map_or("none", |f| f.disc.name()),
        };
        *self
            .shared
            .status
            .write()
            .unwrap_or_else(|p| p.into_inner()) = snap;
    }

    fn emit_peer(&mut self, id: &DeviceId) {
        // Publish first, so a listener that queries the core sees the same state.
        if self.status_dirty {
            self.publish();
        }
        if let Some(rec) = self.shared.table.get(id) {
            let session = self.sessions.get(id);
            let may_browse = session.and_then(LiveSession::may_browse);
            let info = self.shared.peer_info(&rec, session.is_some(), may_browse);
            self.emit(Dispatch::Peer(info));
        }
    }

    fn save_peers(&mut self) -> bool {
        match self.shared.table.save() {
            Ok(()) => {
                self.removals_stored();
                true
            }
            Err(e) => {
                self.storage_problem(e.clone());
                self.removals_failed(&e);
                false
            }
        }
    }

    /// Retry writing removals that did not reach `peers.json` (SR2-06), if any.
    fn retry_removals(&mut self) {
        if self.shared.table.unsaved_removals().is_empty() {
            // Another save (e.g. a pairing) stored them already.
            self.removals_stored();
            return;
        }
        match self.shared.table.save() {
            Ok(()) => self.removals_stored(),
            Err(e) => self.removals_failed(&e),
        }
    }

    fn removals_stored(&mut self) {
        let left: HashSet<DeviceId> = self.shared.table.unsaved_removals().into_iter().collect();
        let stored: Vec<DeviceId> = self
            .removal_reported
            .iter()
            .filter(|p| !left.contains(*p))
            .copied()
            .collect();
        for p in stored {
            self.removal_reported.remove(&p);
            self.log.info(format!("removal of peer {p} is stored now"));
        }
        if left.is_empty() {
            self.removal_retry_at = None;
        }
    }

    /// A save failed while removals were pending: report each peer once as "unpair did not
    /// stick" and retry later.
    fn removals_failed(&mut self, problem: &str) {
        let pending = self.shared.table.unsaved_removals();
        if pending.is_empty() {
            return;
        }
        for peer in pending {
            if self.removal_reported.insert(peer) {
                // Record and publish first, so `diagnostics()` has it when the event arrives.
                self.note_error(format!(
                    "unpair of peer {peer} did not stick: {problem}; it comes back after a restart unless a later write succeeds"
                ));
                self.publish();
                self.ev
                    .send(Dispatch::Diag(DiagnosticEvent::UnpairNotPersisted {
                        peer,
                        problem: problem.to_owned(),
                    }));
            }
        }
        self.removal_retry_at = Some(Instant::now() + REMOVAL_RETRY);
    }

    fn save_state(&mut self) -> bool {
        let ps = self.engine.persistent_state();
        self.state.counter_reserved = ps.counter_reserved;
        self.state.hlc = ps.hlc.0;
        match self.disk.save_state(&self.state) {
            Ok(()) => true,
            Err(e) => {
                self.storage_problem(e);
                false
            }
        }
    }

    fn save_cache(&mut self) {
        if !self.cache_dirty {
            return;
        }
        self.cache_dirty = false;
        if let Err(e) = self.disk.save_cache(&self.cache.snapshot()) {
            self.storage_problem(e);
        }
    }

    fn queue(&mut self, peer: DeviceId, op: Outbound) {
        let Some(live) = &self.live else { return };
        let tx = self.queues.entry(peer).or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(peer_queue(
                live.transport.clone(),
                peer,
                rx,
                self.internal_tx.clone(),
                self.log.clone(),
            ));
            tx
        });
        let _ = tx.send(op);
    }

    fn counters(&mut self, peer: DeviceId) -> &mut PeerCounters {
        self.status_dirty = true;
        self.counters.entry(peer).or_default()
    }

    fn local_info(&self) -> LocalInfo {
        let s = self.shared.settings();
        LocalInfo {
            app_version: truncate_name(&self.cfg.app_version),
            display_name: s.name,
            kind: s.kind,
            limits: Default::default(),
        }
    }

    fn pairing_local(&self) -> pairing::LocalInfo {
        let s = self.shared.settings();
        pairing::LocalInfo {
            pk: self.shared.identity.public_key(),
            name: s.name,
            kind: s.kind,
            disc_key: self.disc.current.clone(),
        }
    }

    fn peer_disc_keys(&self) -> Vec<PeerDiscKeys> {
        self.shared
            .table
            .list()
            .into_iter()
            .filter_map(|p| p.disc)
            .collect()
    }

    fn refresh_discovery_peers(&mut self) {
        let keys = self.peer_disc_keys();
        if let Some(b) = self.finder.as_mut().and_then(|f| f.disc.backend()) {
            b.set_peers(keys);
        }
    }

    fn advertise(&mut self) {
        let now = now_unix();
        let key = self.disc.advertised(nibble_crypto::epoch_of(now)).clone();
        let Some(port) = self.live.as_ref().map(|l| l.port) else {
            return; // silent: nothing is announced
        };
        let r = self
            .finder
            .as_mut()
            .and_then(|f| f.disc.backend())
            .map(|b| b.advertise(Advertisement { key, port }, now));
        if let Some(Err(e)) = r {
            self.note_error(format!("discovery: advertise failed: {e}"));
        }
    }

    /// Candidate addresses for `peer` (cache order) plus `extra` first-time ones.
    fn push_addresses(&self, peer: DeviceId, extra: &[SocketAddr], from_discovery: bool) {
        let Some(live) = &self.live else { return };
        let mut addrs = self.cache.candidates(&peer);
        for a in extra {
            if !addrs.contains(a) {
                addrs.push(*a);
            }
        }
        live.transport.set_addresses(peer, addrs, from_discovery);
    }

    fn remember_pairing_addrs(&mut self, peer: DeviceId, addrs: &[SocketAddr]) {
        let now = now_unix();
        self.cache.add_pairing(peer, addrs, now);
        if self.cfg.loopback_dev {
            for a in addrs.iter().filter(|a| a.ip().is_loopback()) {
                let _ = self.cache.add_manual(Some(peer), *a, now);
            }
        }
        self.cache_dirty = true;
    }

    // ----- engine outputs -----

    fn exec(&mut self, outs: Vec<Output>, ctx: Ctx<'_>) {
        let mut persist_failed = false;
        for o in outs {
            match o {
                Output::Persist(_) => {
                    // Must be on disk before any offer that follows (05 §5.1).
                    persist_failed = !self.save_state();
                }
                Output::SendOffer { peer, offer } => {
                    let peer = crypto_id(peer);
                    if persist_failed {
                        self.note_error(format!(
                            "not offering to peer {peer}: the item counter could not be saved"
                        ));
                        continue;
                    }
                    self.counters(peer).offers_sent += 1;
                    self.queue(peer, Outbound::Send(envelope::Body::ClipOffer(offer)));
                }
                Output::SendAck { peer, ack } => {
                    self.queue(
                        crypto_id(peer),
                        Outbound::Send(envelope::Body::ClipAck(ack)),
                    );
                }
                Output::SendError { peer, code } => {
                    let err = nibble_proto::v1::Error {
                        code: code as i32,
                        ref_msg_id: ctx.msg_id,
                        detail: String::new(),
                    };
                    self.queue(crypto_id(peer), Outbound::Send(envelope::Body::Error(err)));
                }
                Output::SendRequest { peer, request } => {
                    let peer = crypto_id(peer);
                    let rep = ctx
                        .offer
                        .and_then(|o| o.reps.iter().find(|r| r.mime == request.mime));
                    let hash = rep.and_then(|r| nibble_crypto::ContentHash::from_bytes(&r.hash));
                    let (Some(rep), Some(hash)) = (rep, hash) else {
                        // Cannot happen: the engine asks for a pull only while checking an
                        // offer with that rep. Fail the pull so the engine acks UNAVAILABLE.
                        let t = self.time();
                        let outs = self.engine.on_pull_result(
                            sync_id(&peer),
                            request.transfer_id,
                            None,
                            t,
                        );
                        self.exec(outs, Ctx::default());
                        continue;
                    };
                    let expect = PullExpect {
                        mime: request.mime.clone(),
                        size: rep.size,
                        hash,
                    };
                    self.counters(peer).pulls_started += 1;
                    self.queue(peer, Outbound::Pull(request, expect));
                }
                Output::CancelPull { peer, transfer_id } => {
                    self.queue(crypto_id(peer), Outbound::CancelPull(transfer_id));
                }
                Output::ServePull {
                    peer,
                    transfer_id,
                    id,
                    data,
                } => {
                    let peer = crypto_id(peer);
                    self.log.debug(format!(
                        "serving item {} ({} bytes) to peer {peer}",
                        ItemId::from(id),
                        data.len()
                    ));
                    self.counters(peer).pulls_served += 1;
                    self.queue(peer, Outbound::Serve(transfer_id, Bytes::from_owner(data)));
                }
                Output::WriteClipboard(item) => {
                    let id = ItemId::from(item.id);
                    let content = match ImageFormat::from_mime(&item.mime) {
                        Some(format) => Content::Image {
                            format,
                            data: item.data.shared(),
                        },
                        None => {
                            let Ok(text) = String::from_utf8(item.data.as_bytes().to_vec()) else {
                                continue; // checked by the engine (05 §5.5 check 12)
                            };
                            Content::Text(text)
                        }
                    };
                    self.counters(id.origin).applied += 1;
                    self.log.info(format!(
                        "applied item {id} ({} bytes) from peer {}",
                        content.bytes().len(),
                        id.origin
                    ));
                    self.emit(Dispatch::RemoteClip(RemoteClip {
                        id,
                        from: id.origin,
                        content,
                        sensitive: item.sensitive,
                        ttl_seconds: item.ttl_seconds,
                    }));
                }
                Output::ClearClipboard { id, hash } => {
                    self.emit(Dispatch::Clear(ClearClip {
                        id: id.into(),
                        hash,
                    }));
                }
                Output::HeldChanged => {
                    let mut list: Vec<WaitingClip> = self.engine.held().map(Into::into).collect();
                    list.sort_by_key(|w| (w.arrived_unix, w.id));
                    // First, so that a listener that asks sees what it is told.
                    *self
                        .shared
                        .waiting
                        .write()
                        .unwrap_or_else(|p| p.into_inner()) = list.clone();
                    self.emit(Dispatch::Waiting(list));
                }
                Output::Event(e) => self.on_sync_event(e),
            }
        }
    }

    fn on_sync_event(&mut self, e: SyncEvent) {
        match e {
            SyncEvent::LocalItemCreated { id, .. } => {
                self.local_items += 1;
                self.status_dirty = true;
                self.log
                    .info(format!("new local item {}", ItemId::from(id)));
            }
            SyncEvent::OfferDecided {
                peer,
                id,
                status,
                reason,
            } => {
                let peer = crypto_id(peer);
                if matches!(reason, nibble_sync::receive::Reason::ForeignOrigin) {
                    self.counters(peer).foreign_offers += 1;
                    self.note_error(format!("peer {peer} offered an item of another device"));
                }
                self.log.debug(format!(
                    "offer {} from peer {peer}: {status:?} ({reason:?})",
                    id.map(|i| ItemId::from(i).to_string()).unwrap_or_default()
                ));
            }
            SyncEvent::PeerClockAhead { peer, skew_secs } => {
                self.note_error(format!(
                    "peer {} clock is {skew_secs} s ahead; its items are rejected until clocks agree",
                    crypto_id(peer)
                ));
            }
            _ => {}
        }
        self.emit(Dispatch::Diag(DiagnosticEvent::Sync(e)));
    }

    // ----- files (11) -----

    fn now(&self) -> Now {
        Now {
            at: Instant::now(),
            unix: now_unix(),
        }
    }

    /// Let the state machine of the files do something and carry it out.
    fn on_files(&mut self, f: impl FnOnce(&mut Files, Now) -> Vec<Out>) {
        let now = self.now();
        let outs = f(&mut self.files.files, now);
        // First, so that a listener that asks for the transfers sees what it is told.
        self.publish_files();
        for o in outs {
            self.exec_file(o);
        }
        if let Some((seq, r)) = self.files.files.take_records() {
            let records = self.files.records.clone();
            let tx = self.internal_tx.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(e) = records.save(seq, r) {
                    let _ = tx.send(Internal::Files(FileReport::NotSaved(e)));
                }
            });
        }
    }

    fn publish_files(&mut self) {
        if let Some(list) = self.files.files.take_list() {
            *self.shared.files.write().unwrap_or_else(|p| p.into_inner()) = list;
        }
    }

    fn exec_file(&mut self, o: Out) {
        let tx = self.internal_tx.clone();
        let report = move |r| {
            let _ = tx.send(Internal::Files(r));
        };
        let transport = self.live.as_ref().map(|l| l.transport.clone());
        match o {
            Out::Send(peer, body) => self.queue(peer, Outbound::Send(body)),
            Out::Refuse { peer, msg_id, code } => {
                if let Some(t) = transport {
                    tokio::spawn(refuse_file(t, peer, msg_id, code));
                }
            }
            Out::Event(e) => {
                if let crate::FileEvent::Ended(t) = &e {
                    self.log.info(format!(
                        "files {} peer {} ended: {:?}",
                        if t.incoming { "from" } else { "to" },
                        t.peer,
                        t.phase
                    ));
                }
                self.emit(Dispatch::Files(e));
            }
            Out::Inspect(id, sources) => {
                tokio::spawn(async move {
                    report(FileReport::Inspected(id, jobs::inspect(sources).await));
                });
            }
            Out::Receive(job) => {
                let (peer, id, index) = (job.peer, job.id, job.index);
                let records = self.files.files.take_records();
                let store = self.files.records.clone();
                let storage = self.files.storage.clone();
                tokio::spawn(async move {
                    let end = match (transport, storage) {
                        (Some(t), Some(s)) => jobs::receive(job, records, store, s, t).await,
                        _ => Received::Interrupted,
                    };
                    report(FileReport::Received {
                        peer,
                        id,
                        index,
                        end,
                    });
                });
            }
            Out::Serve(job) => {
                let Some(t) = transport else { return };
                let (peer, id, index, msg_id) = (job.peer, job.id, job.index, job.msg_id);
                tokio::spawn(async move {
                    let why = match jobs::serve(job, t.clone()).await {
                        Ok(()) => return,
                        Err(jobs::NotServed::Broken(why)) => why,
                        Err(jobs::NotServed::Refuse(why)) => {
                            tokio::spawn(refuse_file(t, peer, msg_id, ErrorCode::NotAvailable));
                            why
                        }
                    };
                    report(FileReport::NotServed(id, index, why));
                });
            }
            Out::Delete(list) => {
                if let Some(s) = self.files.storage.clone() {
                    tokio::spawn(async move {
                        report(FileReport::Deleted(jobs::delete(list, s).await));
                    });
                }
            }
        }
    }

    fn on_file_report(&mut self, r: FileReport) {
        match r {
            FileReport::Inspected(id, infos) => self.on_files(|f, now| f.inspected(id, infos, now)),
            FileReport::Received {
                peer,
                id,
                index,
                end,
            } => {
                self.log
                    .info(format!("file {index} from peer {peer}: {end:?}"));
                self.on_files(|f, now| f.received(peer, id, index, end, now));
            }
            FileReport::NotServed(id, index, why) => {
                self.log.info(format!("file {index} not sent: {why}"));
                self.on_files(|f, _| {
                    f.served(id, index, why);
                    Vec::new()
                });
            }
            FileReport::Deleted(gone) => self.on_files(|f, _| {
                f.deleted(&gone);
                Vec::new()
            }),
            FileReport::NotSaved(problem) => self.storage_problem(problem),
        }
    }

    /// What we advertise to `peer`.
    fn caps(&self, peer: &DeviceId, grants: &PeerPolicy) -> Vec<Capability> {
        let files = self.files.files.advertised(peer);
        let sharing = self.files.sharing.supported();
        let browse = (files.is_some() || sharing).then(|| sharing && self.may_look(peer));
        caps_for(grants, self.cfg.max_image_bytes, files, browse)
    }

    /// May `peer` look into our shared folders?
    fn may_look(&self, peer: &DeviceId) -> bool {
        self.shared.table.get(peer).is_some_and(|p| p.browse)
    }

    /// Write down what is shared and with whom, now and until it has worked.
    fn save_sharing(&mut self) {
        self.state.shared = self.shared.shared().iter().map(Into::into).collect();
        self.sharing_unsaved = !(self.save_state() & self.save_peers());
    }

    // ----- commands -----

    async fn on_cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Start => self.start().await,
            Cmd::Stop { done } => {
                self.stop().await;
                if let Some(d) = done {
                    let _ = d.send(());
                }
            }
            Cmd::Flush { done } => {
                let _ = done.send(());
            }
            Cmd::OpenWindow => self.open_window(false).await,
            Cmd::OpenCode => self.open_window(true).await,
            Cmd::BrowsePairing(on) => self.set_listing(on).await,
            Cmd::Pair { handle, with } => self.pair(handle, with).await,
            Cmd::CancelPairing => self.cancel_pairing(),
            Cmd::Unpair(peer) => self.remove_peer(peer, RemovalReason::Local),
            Cmd::ChangeGrants(peer, c) => self.change_grants(peer, c),
            Cmd::Submit(clip) => {
                let t = self.time();
                let (image, data) = match clip.content {
                    Content::Text(t) => (None, nibble_sync::ClipData::new(t.into_bytes())),
                    Content::Image { format, data } => {
                        (Some(format), nibble_sync::ClipData::new(data))
                    }
                };
                let outs = self.engine.local_clip(
                    nibble_sync::engine::LocalClip {
                        image,
                        data,
                        sensitivity: clip.sensitivity,
                        source: clip.source,
                        own_write: clip.own_write,
                    },
                    t,
                );
                self.exec(outs, Ctx::default());
            }
            Cmd::ForgetOwn(only_sensitive) => {
                let outs = self.engine.forget_own(only_sensitive);
                self.exec(outs, Ctx::default());
            }
            Cmd::TakeClip(id) => {
                let t = self.time();
                let outs = self.engine.take_held(id.to_sync(), t);
                self.exec(outs, Ctx::default());
            }
            Cmd::DiscardClip(id) => {
                let outs = self.engine.discard_held(id.to_sync());
                self.exec(outs, Ctx::default());
            }
            Cmd::DiscardWaitingClips => {
                let outs = self.engine.discard_all_held();
                self.exec(outs, Ctx::default());
            }
            Cmd::Discovery(e) => self.on_platform_discovery(e),
            Cmd::Network(e) => self.on_network(e).await,
            Cmd::SetListenPolicy(p) => {
                if p == ListenPolicy::OpenWhenSeen && self.cfg.listen_policy != p {
                    self.seen = false;
                }
                self.cfg.listen_policy = p;
                self.apply().await;
            }
            Cmd::ManualAddress { peer, addr } => match addr {
                ManualAddress::Ip(a) => self.add_manual(peer, vec![a]),
                ManualAddress::Host { host, port } => {
                    let tx = self.internal_tx.clone();
                    let log = self.log.clone();
                    tokio::spawn(async move {
                        match tokio::time::timeout(
                            Duration::from_secs(5),
                            tokio::net::lookup_host((host.as_str(), port)),
                        )
                        .await
                        {
                            Ok(Ok(it)) => {
                                let addrs: Vec<SocketAddr> = it.take(8).collect();
                                let _ = tx.send(Internal::Resolved { peer, addrs });
                            }
                            _ => log.warn("manual address: host name not resolved"),
                        }
                    });
                }
            },
            Cmd::SetSettings(s) => self.set_settings(s),
            Cmd::SetMaxImageBytes(max) => self.set_max_image_bytes(max),
            Cmd::SendFiles(id, peer, sources) => {
                // Removed since the call: nothing else would ever end it.
                let known = self.shared.table.contains(&peer);
                self.on_files(|f, now| {
                    let mut outs = f.send(id, peer, sources, now);
                    if !known {
                        outs.extend(f.peer_removed(peer, now));
                    }
                    outs
                });
            }
            Cmd::AnswerFiles(id, accept) => self.on_files(|f, now| f.answer(id, accept, now)),
            Cmd::CancelFiles(id) => self.on_files(|f, now| f.cancel(id, now)),
            Cmd::SetFileFolder(folder) => {
                self.files.files.folder = folder.clone();
                self.state.file_folder = folder;
                self.save_state();
            }
            Cmd::CopyFiles(id, peer, from, files) => {
                let known = self.shared.table.contains(&peer);
                self.on_files(|f, now| {
                    let mut outs = f.copy(id, peer, from, files, now);
                    if !known {
                        outs.extend(f.peer_removed(peer, now));
                    }
                    outs
                });
            }
            Cmd::Shared { removed } => {
                if let Some(id) = removed {
                    self.files.sharing.stop_folder(id);
                }
                self.save_sharing();
            }
            Cmd::KeepAlive(d) => {
                if let Some(l) = &self.live {
                    l.transport.set_keep_alive(d);
                }
                self.cfg.transport.keep_alive = d;
            }
        }
    }

    async fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        self.seen = false;
        self.reported_silent = false;
        self.network = network_signature(&*self.hooks);
        self.apply().await;
    }

    fn pairing_in_progress(&self) -> bool {
        self.window_pending > 0
            || self.window_id.is_some()
            || self.dialing
            || self.pairing_task.is_some()
            || self.hold_until.is_some_and(|t| Instant::now() < t)
    }

    /// Brings transport and discovery to what the policy, the restriction and a pairing in
    /// progress ask for. Cheap when nothing changes.
    async fn apply(&mut self) {
        if !self.started {
            return;
        }
        let w = wanted(
            self.cfg.listen_policy,
            self.seen,
            self.pairing_in_progress(),
            self.hooks.chosen_interfaces(),
            !matches!(
                self.cfg.discovery,
                DiscoveryMode::None | DiscoveryMode::External
            ),
        );
        if self
            .live
            .as_ref()
            .is_some_and(|l| !w.open || l.only != w.only)
        {
            self.close().await;
        }
        if w.open {
            if self.live.is_none() {
                self.open(w.only).await;
            }
            self.update_list(w.apart);
            return;
        }
        let list = self.listing && !w.apart;
        let only = if w.browse { w.only } else { None };
        if self
            .finder
            .as_ref()
            .is_some_and(|f| !(w.browse || list) || f.browsing && !w.browse || f.only != only)
        {
            self.stop_finder();
        }
        if (w.browse || list) && self.finder.is_none() {
            self.start_finder(only);
        }
        if w.browse {
            self.browse();
        }
        self.update_list(w.apart);
        if !self.reported_silent {
            self.reported_silent = true;
            self.shared.running.store(true, Ordering::Release);
            self.status_dirty = true;
            self.log.info("silent: not listening and not announcing");
            self.emit(Dispatch::Status(CoreStatus::Silent));
        }
    }

    /// Bind the transport and announce. A bind that fails ends the core.
    async fn open(&mut self, only: Option<Vec<String>>) {
        let settings = self.shared.settings();
        let mut tc = self.cfg.transport.clone();
        let port = self.cfg.port.or(self.state.port).unwrap_or(0);
        tc.bind = BindConfig {
            addr: self.cfg.bind,
            port,
        };
        tc.local = self.local_info();
        tc.extra_local_prefixes = settings.extra_local_prefixes.clone();
        // Peers we know get their own caps, with `clip.image`, right after the start.
        tc.default_caps = caps_for(&PeerPolicy::default(), 0, None, None);
        if self.hooks.wants_bind_socket() {
            tc.bind_hook = Some(bind_hook(self.hooks.clone()));
        }
        tc.interfaces = Some(interface_source(self.hooks.clone(), only.clone()));
        tc.only_on_link = only.is_some();
        let started = Transport::start(tc, self.shared.identity.clone(), self.pins.clone()).await;
        let (transport, t_rx) = match started {
            Ok(x) => x,
            Err(e) => {
                let error = e.to_string();
                self.note(
                    crate::api::LogLevel::Error,
                    format!("start failed: {error}"),
                );
                self.ev
                    .send(Dispatch::Status(CoreStatus::StartFailed { error }));
                if self.shared.running.load(Ordering::Acquire) {
                    self.stop().await;
                } else {
                    self.started = false;
                    self.reset_pairing_hold();
                    self.stop_finder();
                    self.stop_looker();
                }
                return;
            }
        };
        let bound = transport.bound();
        let bind_ip = match self.cfg.bind {
            BindAddr::Specific(ip) => Some(ip),
            BindAddr::Wildcard => None,
        };
        let on_link = on_link_prefixes(&*self.hooks, only.as_deref(), bind_ip);
        self.cache
            .set_scope(on_link, settings.extra_local_prefixes.clone());
        for p in self.shared.table.list() {
            transport.set_peer(p.pk, Some(self.caps(&p.id(), &p.grants)));
        }
        let sink = Arc::new(Sink {
            table: self.shared.table.clone(),
            pins: self.pins.clone(),
            own: self.shared.identity.public_key(),
            internal: self.internal_tx.clone(),
        });
        let (pairing, p_rx) = PairingService::start(
            transport.clone(),
            self.pairing_local(),
            sink,
            self.cfg.pairing,
            self.lockout.clone(),
        );
        *self
            .shared
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(transport.clone());
        self.live = Some(Live {
            transport,
            t_rx,
            pairing,
            p_rx,
            port: bound.local.port(),
            bind_ip,
            only: only.clone(),
        });
        for p in self.shared.table.list() {
            self.push_addresses(p.id(), &[], false);
        }
        // Discovery that was already browsing for us goes on; else it starts now.
        if self.finder.as_ref().is_some_and(|f| f.only != only) {
            self.stop_finder();
        }
        if self.finder.is_none() {
            self.start_finder(only);
        }
        self.advertise();
        self.browse();
        self.reported_silent = false;
        self.shared.running.store(true, Ordering::Release);
        self.status_dirty = true;
        self.log.info(format!(
            "started on {} (per-install port: {})",
            bound.local, bound.preferred_port
        ));
        self.note_tcp(&bound);
        self.emit(Dispatch::Status(CoreStatus::Started {
            local_addr: bound.local,
            per_install_port: bound.preferred_port,
        }));
    }

    fn start_finder(&mut self, only: Option<Vec<String>>) {
        let extra = self.shared.settings().extra_local_prefixes;
        let bind_ip = self.live.as_ref().and_then(|l| l.bind_ip);
        let on_link = on_link_prefixes(&*self.hooks, only.as_deref(), bind_ip);
        self.cache.set_scope(on_link.clone(), extra.clone());
        let (d_tx, d_rx) = mpsc::unbounded_channel();
        let disc = self.make_discovery(d_tx, on_link, &extra, only.as_deref());
        self.finder = Some(Finder {
            disc,
            d_rx,
            only,
            browsing: false,
            listing: false,
        });
        self.refresh_discovery_peers();
        self.status_dirty = true;
    }

    /// Look for paired devices, if the finder does not yet.
    fn browse(&mut self) {
        let Some(f) = self.finder.as_mut().filter(|f| !f.browsing) else {
            return;
        };
        f.browsing = true;
        if let Some(Err(e)) = f.disc.backend().map(|b| b.browse()) {
            self.note_error(format!("discovery: browse failed: {e}"));
        }
    }

    /// Look for devices with a code while the user looks at the list: with the finder, or `apart`
    /// from it. Never touches the transport or what is announced (03 §3.4a).
    fn update_list(&mut self, apart: bool) {
        let list = self.started && self.listing;
        if self.looker.is_some() && !(list && apart) {
            self.stop_looker();
        }
        if let Some(f) = self.finder.as_mut()
            && f.listing != (list && !apart)
        {
            f.listing = !f.listing;
            let r = f.disc.backend().map(|b| b.browse_pairing(f.listing));
            if !f.listing {
                self.forget_found();
            }
            self.list_failed(r);
        }
        if list && apart && self.looker.is_none() {
            let extra = self.shared.settings().extra_local_prefixes;
            let (d_tx, d_rx) = mpsc::unbounded_channel();
            let mut disc = self.make_discovery(d_tx, Vec::new(), &extra, None);
            let r = disc.backend().map(|b| b.browse_pairing(true));
            self.looker = Some(Finder {
                disc,
                d_rx,
                only: None,
                browsing: false,
                listing: true,
            });
            self.status_dirty = true;
            self.list_failed(r);
        }
    }

    fn list_failed(&mut self, r: Option<Result<(), DiscoveryError>>) {
        if let Some(Err(e)) = r {
            self.note_error(format!("discovery: looking for devices failed: {e}"));
        }
    }

    fn stop_looker(&mut self) {
        if let Some(mut f) = self.looker.take() {
            self.forget_found();
            if let Some(b) = f.disc.backend() {
                b.stop();
            }
            self.status_dirty = true;
        }
    }

    /// Nobody tells us any more when these go away.
    fn forget_found(&mut self) {
        for d in std::mem::take(&mut self.found) {
            self.emit(Dispatch::Pairing(PairingUpdate::DeviceLost {
                instance: d.instance,
            }));
        }
    }

    /// Announce our window with a code, or end that (06 §6.7).
    fn advertise_pairing(&mut self) {
        let adv = match (&self.code_instance, &self.live) {
            (Some(instance), Some(live)) => {
                let s = self.shared.settings();
                Some(PairingAdvertisement {
                    instance: *instance,
                    name: s.name,
                    kind: kind_word(s.kind).to_owned(),
                    port: live.port,
                })
            }
            _ => None,
        };
        if let Some(Err(e)) = self
            .finder
            .as_mut()
            .and_then(|f| f.disc.backend())
            .map(|b| b.advertise_pairing(adv))
        {
            self.note_error(format!("discovery: announcing the code failed: {e}"));
        }
    }

    async fn set_listing(&mut self, on: bool) {
        if !self.started {
            return;
        }
        if on && self.listing {
            for d in self.found.clone() {
                self.emit(Dispatch::Pairing(PairingUpdate::DeviceFound(d)));
            }
            return;
        }
        self.listing = on;
        if !on {
            self.found.clear();
        }
        self.apply().await;
    }

    fn device_found(&mut self, mut d: PairingDevice) {
        if !self.listing || self.code_instance == Some(d.instance) {
            return;
        }
        d.addrs.truncate(MAX_ANNOUNCED_ADDRS);
        match self.found.iter().position(|f| f.instance == d.instance) {
            Some(i) if self.found[i] == d => return,
            Some(i) => self.found[i] = d.clone(),
            None if self.found.len() >= MAX_FOUND => return,
            None => self.found.push(d.clone()),
        }
        self.emit(Dispatch::Pairing(PairingUpdate::DeviceFound(d)));
    }

    fn device_lost(&mut self, instance: DiscTag) {
        let n = self.found.len();
        self.found.retain(|f| f.instance != instance);
        if self.found.len() < n {
            self.emit(Dispatch::Pairing(PairingUpdate::DeviceLost { instance }));
        }
    }

    fn stop_finder(&mut self) {
        if let Some(mut f) = self.finder.take() {
            if f.listing {
                self.forget_found();
            }
            if let Some(b) = f.disc.backend() {
                b.stop();
            }
            self.status_dirty = true;
        }
    }

    fn tick_discovery(&mut self, now: u64) {
        let finders = [&mut self.finder, &mut self.looker];
        let failed: Vec<String> = finders
            .into_iter()
            .filter_map(|f| f.as_mut()?.disc.backend()?.tick(now).err())
            .map(|e| format!("discovery: {e}"))
            .collect();
        for e in failed {
            self.note_error(e);
        }
    }

    fn reset_pairing_hold(&mut self) {
        self.window_pending = 0;
        self.window_id = None;
        self.hold_until = None;
    }

    // Without the backend features, `only` has nothing to restrict.
    #[cfg_attr(not(any(feature = "mdns", feature = "avahi")), allow(unused_variables))]
    fn make_discovery(
        &mut self,
        d_tx: mpsc::UnboundedSender<DiscoveryEvent>,
        on_link: Vec<IpPrefix>,
        extra: &[IpPrefix],
        only: Option<&[String]>,
    ) -> Disc {
        let sink: EventSink = Arc::new(move |e| {
            let _ = d_tx.send(e);
        });
        match self.cfg.discovery.clone() {
            DiscoveryMode::None => Disc::None,
            DiscoveryMode::External => {
                let mut f = ExternalFeed::new(Arc::new(HookControl(self.ev.clone())), sink);
                f.set_scope(on_link, extra.to_vec());
                Disc::External(Box::new(f))
            }
            #[cfg(feature = "mdns")]
            DiscoveryMode::Mdns {
                ipv6,
                only_interfaces,
            } => {
                let only_interfaces = only.map(<[String]>::to_vec).unwrap_or(only_interfaces);
                let cfg = nibble_discovery::MdnsConfig {
                    ipv6,
                    extra_local_prefixes: extra.to_vec(),
                    #[cfg(feature = "avahi")]
                    only_interfaces: only_interfaces.clone(),
                    #[cfg(not(feature = "avahi"))]
                    only_interfaces,
                };
                match nibble_discovery::MdnsBackend::new(cfg, sink.clone()) {
                    Ok(b) => Disc::Mdns(Box::new(b)),
                    Err(e) => {
                        self.note_error(format!("discovery: mdns-sd unavailable: {e}"));
                        #[cfg(feature = "avahi")]
                        {
                            self.make_avahi(sink, ipv6, only_interfaces, extra)
                        }
                        #[cfg(not(feature = "avahi"))]
                        {
                            Disc::None
                        }
                    }
                }
            }
            #[cfg(feature = "avahi")]
            DiscoveryMode::Avahi {
                ipv6,
                only_interfaces,
            } => {
                let only_interfaces = only.map(<[String]>::to_vec).unwrap_or(only_interfaces);
                self.make_avahi(sink, ipv6, only_interfaces, extra)
            }
        }
    }

    #[cfg(feature = "avahi")]
    fn make_avahi(
        &mut self,
        sink: EventSink,
        ipv6: bool,
        only_interfaces: Vec<String>,
        extra: &[IpPrefix],
    ) -> Disc {
        let cfg = nibble_discovery::AvahiConfig {
            ipv6,
            extra_local_prefixes: extra.to_vec(),
            only_interfaces,
            ..nibble_discovery::AvahiConfig::default()
        };
        match nibble_discovery::AvahiBackend::new(cfg, sink) {
            Ok(b) => {
                self.log
                    .info("discovery: using the Avahi D-Bus backend".to_owned());
                Disc::Avahi(Box::new(b))
            }
            Err(e) => {
                self.note_error(format!("discovery unavailable: {e}"));
                Disc::None
            }
        }
    }

    async fn stop(&mut self) {
        if !self.started {
            return;
        }
        self.started = false;
        self.shared.running.store(false, Ordering::Release);
        if let Some((handle, task)) = self.pairing_task.take() {
            task.abort();
            self.finish_initiator(handle, Err(PairFailure::Cancelled));
        }
        self.shared.pair_busy.store(false, Ordering::Release);
        self.reset_pairing_hold();
        self.listing = false;
        self.close().await;
        let outs = self.engine.discard_sensitive_held();
        self.exec(outs, Ctx::default());
        self.stop_finder();
        self.stop_looker();
        self.save_state();
        if let Some((seq, r)) = self.files.files.take_records()
            && let Err(e) = self.files.records.save(seq, r)
        {
            self.storage_problem(e);
        }
        self.cache_dirty = true;
        self.save_cache();
        self.retry_removals();
        // Publish before the event, so a listener reading diagnostics sees the stopped state.
        self.status_dirty = true;
        self.publish();
        self.log.info("stopped");
        self.emit(Dispatch::Status(CoreStatus::Stopped));
    }

    /// Leave the network: end the sessions, close the transport, stop discovery.
    async fn close(&mut self) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        live.pairing.cancel_window();
        self.code_instance = None;
        self.stop_finder();
        let ended: Vec<DeviceId> = self.sessions.keys().copied().collect();
        self.sessions.clear();
        self.queues.clear();
        for peer in &ended {
            let outs = self.engine.peer_disconnected(&sync_id(peer));
            self.exec(outs, Ctx::default());
            self.on_files(|f, _| {
                f.session_down(*peer);
                Vec::new()
            });
        }
        // Drain transport events while it closes, so it never blocks on a full channel.
        {
            let fut = live.transport.shutdown();
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    () = &mut fut => break,
                    e = live.t_rx.recv() => if e.is_none() { (&mut fut).await; break; },
                }
            }
        }
        // Only now: a refusal before the goodbye would end a copy that can go on later.
        for peer in &ended {
            self.files.sharing.stop_peer(peer);
        }
        *self
            .shared
            .transport
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.status_dirty = true;
        for peer in &ended {
            self.emit_peer(peer);
        }
        self.save_cache();
        let bound = live.transport.bound().local;
        drop(live);
        released(bound).await;
    }

    /// Where other devices on the local network reach us.
    fn own_addrs(&self, live: &Live) -> Vec<SocketAddr> {
        let extra = self.shared.settings().extra_local_prefixes;
        listening_addrs(
            &*self.hooks,
            live.bind_ip,
            live.port,
            &extra,
            self.cfg.loopback_dev,
        )
    }

    /// Open a window for a code or a link.
    async fn open_window(&mut self, code: bool) {
        // Counted before `apply`, so that a silent core opens for it.
        self.window_pending += 1;
        self.apply().await;
        let Some(live) = &self.live else {
            self.window_pending = self.window_pending.saturating_sub(1);
            self.emit(Dispatch::Pairing(PairingUpdate::WindowFailed {
                error: "the core is not running".into(),
                retry_in: None,
            }));
            return;
        };
        let addrs = self.own_addrs(live);
        let tx = self.internal_tx.clone();
        let expires_in = Duration::from_millis(self.cfg.pairing.secret_lifetime_ms);
        // Asked for here, not in the task: tasks may run in another order than we were called.
        if code {
            let opened = live.pairing.open_code_window();
            tokio::spawn(async move {
                let r = opened.await.map(|w| PairingUpdate::Code {
                    code: w.code,
                    addrs,
                    expires_in,
                    renewed: false,
                });
                let _ = tx.send(Internal::Window(r));
            });
        } else {
            let opened = live.pairing.open_window(addrs);
            tokio::spawn(async move {
                let r = opened.await.map(|w| PairingUpdate::WindowOpened {
                    uri: w.uri,
                    expires_in,
                });
                let _ = tx.send(Internal::Window(r));
            });
        }
    }

    async fn pair(&mut self, handle: PairingHandle, with: PairWith) {
        self.dialing = true;
        self.apply().await;
        self.dialing = false;
        let Some(live) = &self.live else {
            self.shared.pair_busy.store(false, Ordering::Release);
            self.finish_initiator(handle, Err(PairFailure::Cancelled));
            return;
        };
        let pairing = live.pairing.clone();
        let tx = self.internal_tx.clone();
        let task = tokio::spawn(async move {
            let r = match with {
                PairWith::Uri(uri) => pairing.pair_from_uri(&uri).await,
                PairWith::Code(code, addrs) => pairing.pair_from_code(code, addrs).await,
            };
            let _ = tx.send(Internal::PairDone(handle, r));
        });
        self.pairing_task = Some((handle, task));
    }

    fn finish_initiator(
        &self,
        handle: PairingHandle,
        r: Result<Box<pairing::PairedInfo>, PairFailure>,
    ) {
        self.ev.send(Dispatch::Pairing(PairingUpdate::Initiator {
            handle,
            event: InitiatorEvent::Finished(r),
        }));
    }

    fn cancel_pairing(&mut self) {
        if let Some(live) = &self.live {
            live.pairing.cancel_window();
        }
        if let Some((handle, task)) = self.pairing_task.take() {
            task.abort();
            self.shared.pair_busy.store(false, Ordering::Release);
            self.finish_initiator(handle, Err(PairFailure::Cancelled));
        }
    }

    fn change_grants(&mut self, peer: DeviceId, change: PeerGrantsChange) {
        let Some((pk, g)) = self.shared.table.update(&peer, |p| {
            change.apply(&mut p.grants);
            p.files = change.files.unwrap_or(p.files);
            p.browse = change.browse.unwrap_or(p.browse);
            (p.pk, p.grants)
        }) else {
            return;
        };
        if change.browse == Some(false) {
            self.files.sharing.stop_peer(&peer);
        }
        let saved = self.save_peers();
        self.sharing_unsaved |= !saved && change.browse.is_some();
        let outs = self.engine.set_peer_policy(sync_id(&peer), g);
        self.exec(outs, Ctx::default());
        if let Some(files) = change.files {
            // Before the capabilities: `FileCancel` for what is on its way.
            self.on_files(|f, now| f.set_access(peer, files, now));
        }
        if let Some(l) = &self.live {
            // A live session gets a CapabilityUpdate; CapsChanged updates the engine.
            l.transport.set_peer(pk, Some(self.caps(&peer, &g)));
        }
        self.emit_peer(&peer);
    }

    fn set_max_image_bytes(&mut self, max: u64) {
        self.cfg.max_image_bytes = max;
        let outs = self.engine.set_max_image_bytes(max);
        self.exec(outs, Ctx::default());
        if let Some(l) = &self.live {
            // Live sessions get a CapabilityUpdate; CapsChanged updates the engine.
            for p in self.shared.table.list() {
                l.transport
                    .set_peer(p.pk, Some(self.caps(&p.id(), &p.grants)));
            }
        }
        self.log.info(if max == 0 {
            "images are not synced"
        } else {
            "images are synced"
        });
    }

    fn set_settings(&mut self, s: Settings) {
        let s = Settings {
            name: truncate_name(s.name.trim()),
            ..s
        };
        let old = self.shared.settings();
        *self
            .shared
            .settings
            .write()
            .unwrap_or_else(|p| p.into_inner()) = s.clone();
        self.state.name = Some(s.name.clone());
        self.state.kind = Some(s.kind as i32);
        self.state.extra_local_prefixes = s
            .extra_local_prefixes
            .iter()
            .map(ToString::to_string)
            .collect();
        self.save_state();
        let bind_ip = self.live.as_ref().and_then(|l| l.bind_ip);
        let only = self.finder.as_ref().and_then(|f| f.only.clone());
        let on_link = if self.started {
            on_link_prefixes(&*self.hooks, only.as_deref(), bind_ip)
        } else {
            Vec::new()
        };
        self.cache
            .set_scope(on_link.clone(), s.extra_local_prefixes.clone());
        let info = self.local_info();
        let plocal = self.pairing_local();
        if let Some(l) = self.live.as_mut() {
            l.transport.set_local_info(info);
            l.transport
                .set_extra_local_prefixes(s.extra_local_prefixes.clone());
            l.pairing.set_local(plocal);
        }
        if let Some(Disc::External(f)) = self.finder.as_mut().map(|f| &mut f.disc) {
            f.set_scope(on_link, s.extra_local_prefixes.clone());
        }
        if old.name != s.name {
            let peers: Vec<DeviceId> = self.sessions.keys().copied().collect();
            for p in peers {
                self.queue(
                    p,
                    Outbound::Send(envelope::Body::DeviceInfo(DeviceInfoUpdate {
                        display_name: s.name.clone(),
                    })),
                );
            }
        }
        self.log.info("settings changed");
    }

    fn add_manual(&mut self, peer: Option<DeviceId>, addrs: Vec<SocketAddr>) {
        let now = now_unix();
        for a in addrs {
            if let Err(e) = self.cache.add_manual(peer, a, now) {
                self.note_error(format!("manual address {a}: {e}"));
                continue;
            }
            self.cache_dirty = true;
        }
        self.save_cache();
        match peer {
            Some(p) => self.push_addresses(p, &[], false),
            None => {
                for p in self.shared.table.list() {
                    self.push_addresses(p.id(), &[], false);
                }
            }
        }
    }

    fn on_platform_discovery(&mut self, e: PlatformDiscoveryEvent) {
        let now = now_unix();
        let Some(Disc::External(f)) = self.finder.as_mut().map(|f| &mut f.disc) else {
            return;
        };
        match e {
            PlatformDiscoveryEvent::Resolved { instance, addrs } => {
                f.push_resolved(&instance, addrs, now)
            }
            PlatformDiscoveryEvent::Lost { instance } => f.push_lost(&instance, now),
            PlatformDiscoveryEvent::RegistrationFailed => f.reregister(),
            PlatformDiscoveryEvent::PairingResolved {
                instance,
                txt,
                addrs,
            } => f.push_pairing_resolved(&instance, &txt, addrs),
            PlatformDiscoveryEvent::PairingLost { instance } => f.push_pairing_lost(&instance),
        }
    }

    async fn on_network(&mut self, e: NetworkEvent) {
        let rebind = match e {
            NetworkEvent::Rebind { addr } => Some(addr),
            _ => None,
        };
        let was_live = self.live.is_some();
        // While not bound (stopped or silent): the address for the next bind.
        if let Some(addr) = rebind
            && !was_live
        {
            self.cfg.bind = BindAddr::Specific(addr);
        }
        if !self.started {
            return;
        }
        let network = network_signature(&*self.hooks);
        if network != self.network || matches!(e, NetworkEvent::Moved) {
            self.network = network;
            self.seen = false;
        }
        // Go silent, if that is due, before anything is announced on the new network.
        self.apply().await;
        if !was_live && self.live.is_some() {
            return; // just bound and announced
        }
        let mut rebound = None;
        if let Some(live) = self.live.as_mut() {
            if let Some(addr) = rebind {
                match live.transport.rebind(BindConfig {
                    addr: BindAddr::Specific(addr),
                    port: live.port,
                }) {
                    Ok(b) => {
                        live.port = b.local.port();
                        live.bind_ip = Some(addr);
                        self.cfg.bind = BindAddr::Specific(addr);
                        rebound = Some(b);
                    }
                    Err(e) => {
                        let msg = format!("rebind to {addr} failed: {e}");
                        self.note_error(msg);
                        return;
                    }
                }
            } else {
                live.transport.network_changed();
            }
        } else if let Some(addr) = rebind {
            self.cfg.bind = BindAddr::Specific(addr);
        }
        let bind_ip = self.live.as_ref().and_then(|l| l.bind_ip);
        let only = self.finder.as_ref().and_then(|f| f.only.clone());
        let on_link = on_link_prefixes(&*self.hooks, only.as_deref(), bind_ip);
        let extra = self.shared.settings().extra_local_prefixes;
        self.cache.set_scope(on_link.clone(), extra.clone());
        if let Some(Disc::External(f)) = self.finder.as_mut().map(|f| &mut f.disc) {
            f.set_scope(on_link, extra);
        }
        let now = now_unix();
        self.tick_discovery(now);
        if self.live.is_some() {
            self.advertise();
            self.advertise_pairing();
            if let Some(Disc::External(f)) = self.finder.as_mut().map(|f| &mut f.disc) {
                f.reregister();
            }
        }
        if let Some(b) = rebound {
            self.note_tcp(&b);
        }
        self.status_dirty = true;
    }

    // ----- unpair (02 §2.5) -----

    /// Remove `peer`: pin first (ADR 0010 #47), then its state and queued items, then the
    /// transport, then rotate our `disc_key` and tell the remaining peers.
    fn remove_peer(&mut self, peer: DeviceId, reason: RemovalReason) {
        let Some(rec) = self.shared.table.get(&peer) else {
            return;
        };
        // 1. From now on the peer fails the TLS handshake.
        self.pins.remove(&rec.pk);
        let (_, problems) = self.shared.table.remove(&peer);
        for p in problems {
            self.storage_problem(p);
        }
        if self.shared.table.unsaved_removals().contains(&peer) {
            // Pin stays removed; retry the write soon (SR2-06).
            self.removal_reported.remove(&peer);
            self.removal_retry_at = Some(Instant::now() + REMOVAL_FIRST_RETRY);
        }
        self.cache.forget_peer(&peer);
        self.cache_dirty = true;
        self.save_cache();
        let outs = self.engine.remove_peer(&sync_id(&peer));
        self.exec(outs, Ctx::default());
        self.on_files(|f, now| f.peer_removed(peer, now));
        self.files.sharing.forget(&peer);
        self.sessions.remove(&peer);
        self.queues.remove(&peer);
        self.disc_update_at.remove(&peer);
        self.disc_update_pending.remove(&peer);
        self.info_update_at.remove(&peer);
        self.status_dirty = true;
        // 2. Unpair on a live session (≤ 1 s), or just close everything with the peer.
        if let Some(l) = &self.live {
            let t = l.transport.clone();
            match reason {
                RemovalReason::Local => {
                    tokio::spawn(async move { t.unpair(peer).await });
                }
                RemovalReason::ByPeer => t.remove_peer(peer, CloseCode::NoError),
            }
        }
        self.refresh_discovery_peers();
        // 3. Rotate our key so the removed peer cannot recognise our announcements.
        self.rotate_disc_key();
        self.log.info(match reason {
            RemovalReason::Local => format!("removed peer {peer}"),
            RemovalReason::ByPeer => format!("peer {peer} removed this device"),
        });
        self.emit(Dispatch::Removed(peer, reason));
    }

    fn rotate_disc_key(&mut self) {
        let epoch = current_epoch();
        let advertised = self.disc.advertised(epoch).clone();
        let next = OwnDisc {
            current: DiscKey::generate(),
            prev: Some(advertised),
            epoch_start: epoch + 1,
        };
        let secrets = &self.disk.secrets;
        let r = secrets
            .store(
                keys::DISC_KEY_PREV,
                next.prev.as_ref().expect("set").as_bytes(),
            )
            .and_then(|()| secrets.store(keys::DISC_KEY, next.current.as_bytes()));
        if let Err(e) = r {
            // Keep using the old key: peers would otherwise lose us after a restart.
            self.storage_problem(format!("disc key rotation: {e}"));
            return;
        }
        self.disc = next;
        self.state.disc_epoch_start = self.disc.epoch_start;
        self.save_state();
        let plocal = self.pairing_local();
        if let Some(l) = &self.live {
            l.pairing.set_local(plocal);
        }
        let update = DiscoveryKeyUpdate {
            disc_key: self.disc.current.as_bytes().to_vec(),
            epoch_start: self.disc.epoch_start,
        };
        let peers: Vec<DeviceId> = self.sessions.keys().copied().collect();
        for p in peers {
            self.queue(p, Outbound::Send(envelope::Body::DiscKey(update.clone())));
        }
        self.advertise();
    }

    // ----- internal -----

    fn on_internal(&mut self, i: Internal) {
        match i {
            Internal::Paired(p) => self.on_paired(*p),
            Internal::PullStartFailed { peer, transfer_id } => {
                let t = self.time();
                let outs = self
                    .engine
                    .on_pull_result(sync_id(&peer), transfer_id, None, t);
                self.exec(outs, Ctx::default());
            }
            Internal::PairDone(handle, r) => {
                if self
                    .pairing_task
                    .as_ref()
                    .is_some_and(|(h, _)| *h == handle)
                {
                    self.pairing_task = None;
                    self.hold_a_moment();
                    self.shared.pair_busy.store(false, Ordering::Release);
                    match &r {
                        Ok(info) if !info.peer_confirmed => self
                            .log
                            .info("paired, but the other device did not confirm: check its screen"),
                        Ok(_) => {}
                        Err(f) => self.log.info(format!("pairing failed: {f}")),
                    }
                    self.finish_initiator(handle, r);
                }
            }
            Internal::Window(r) => match r {
                Ok(shown) => {
                    self.log.info("pairing window opened");
                    self.emit(Dispatch::Pairing(shown));
                }
                Err(e) => {
                    self.window_pending = self.window_pending.saturating_sub(1);
                    self.note_error(format!("pairing window: {e}"));
                    self.emit(Dispatch::Pairing(PairingUpdate::WindowFailed {
                        error: e.to_string(),
                        retry_in: match e {
                            pairing::OpenError::LockedOut { retry_in_ms } => {
                                Some(Duration::from_millis(retry_in_ms))
                            }
                            pairing::OpenError::Uri(_) => None,
                        },
                    }));
                }
            },
            Internal::Resolved { peer, addrs } => self.add_manual(peer, addrs),
            Internal::Files(r) => self.on_file_report(r),
        }
    }

    /// After the sink stored and pinned a peer (02 §2.4).
    fn on_paired(&mut self, p: PeerPaired) {
        let id = p.pk.device_id();
        let Some(rec) = self.shared.table.get(&id) else {
            return;
        };
        // Re-pairing replaces the cached addresses (02 §2.4).
        self.cache.forget_peer(&id);
        self.remember_pairing_addrs(id, &p.addrs);
        self.save_cache();
        let outs = self.engine.set_peer_policy(sync_id(&id), rec.grants);
        self.exec(outs, Ctx::default());
        self.on_files(|f, now| f.set_access(id, rec.files, now));
        if let Some(l) = &self.live {
            l.transport
                .set_peer(p.pk, Some(self.caps(&id, &rec.grants)));
            l.transport.skip_grace_once(id);
        }
        self.push_addresses(id, &p.addrs, false);
        self.refresh_discovery_peers();
        self.log.info(format!(
            "paired with peer {id} ({})",
            if p.unconfirmed {
                "unconfirmed"
            } else {
                "confirmed"
            }
        ));
        self.emit_peer(&id);
    }

    // ----- pairing events -----

    /// Stay on the network long enough for the other device to get the last message.
    fn hold_a_moment(&mut self) {
        let linger = self.cfg.pairing.reject_linger_ms + 500;
        self.hold_until = Some(Instant::now() + Duration::from_millis(linger));
    }

    fn on_pairing(&mut self, e: PairingEvent) {
        match e {
            PairingEvent::Responder(r) => {
                match &r {
                    ResponderEvent::WindowOpened { window, code, .. } => {
                        self.window_pending = self.window_pending.saturating_sub(1);
                        self.window_id = Some(*window);
                        self.code_instance = code.then(DiscTag::random);
                        self.advertise_pairing();
                    }
                    ResponderEvent::NewCode { code, .. } => {
                        self.log.info("wrong pairing code: showing a new one");
                        let update = PairingUpdate::Code {
                            code: code.clone(),
                            addrs: self.live.as_ref().map_or(vec![], |l| self.own_addrs(l)),
                            expires_in: Duration::from_millis(self.cfg.pairing.secret_lifetime_ms),
                            renewed: true,
                        };
                        self.emit(Dispatch::Pairing(update));
                        return;
                    }
                    ResponderEvent::WindowClosed { window, .. }
                        if self.window_id == Some(*window) =>
                    {
                        self.window_id = None;
                        if self.code_instance.take().is_some() {
                            self.advertise_pairing();
                        }
                        self.hold_a_moment();
                    }
                    _ => {}
                }
                self.emit(Dispatch::Pairing(PairingUpdate::Responder(r)));
            }
            PairingEvent::Initiator(event) => {
                // Progress of the running attempt; its result comes with `PairDone`, so
                // `Finished` is reported exactly once, in order with the attempt's end.
                let Some((handle, _)) = &self.pairing_task else {
                    return; // an aborted or finished attempt
                };
                if matches!(event, InitiatorEvent::Finished(_)) {
                    return;
                }
                let handle = *handle;
                self.emit(Dispatch::Pairing(PairingUpdate::Initiator {
                    handle,
                    event,
                }));
            }
        }
    }

    // ----- discovery events -----

    async fn on_discovery(&mut self, e: DiscoveryEvent) {
        match e {
            DiscoveryEvent::Resolved { peer, addrs, .. } => {
                if !self.shared.table.contains(&peer) {
                    return;
                }
                let out = self.cache.add_discovered(peer, &addrs, now_unix());
                if out.added > 0 {
                    self.cache_dirty = true;
                    self.log.debug(format!(
                        "discovered {} new address(es) of peer {peer}",
                        out.added
                    ));
                    self.push_addresses(peer, &[], out.backoff_reset);
                }
                if self.cfg.listen_policy == ListenPolicy::OpenWhenSeen && !self.seen {
                    self.log
                        .debug(format!("peer {peer} is on this network: opening"));
                    self.seen = true;
                    self.apply().await;
                }
            }
            DiscoveryEvent::Lost { peer, .. } => {
                self.log
                    .debug(format!("an instance of peer {peer} went away"));
            }
            DiscoveryEvent::PairingFound(d) => self.device_found(d),
            DiscoveryEvent::PairingLost { instance } => self.device_lost(instance),
        }
    }

    /// [`Actor::looker`] may be on networks that were not chosen: only the list may come from it.
    fn on_looker(&mut self, e: DiscoveryEvent) {
        match e {
            DiscoveryEvent::PairingFound(d) => self.device_found(d),
            DiscoveryEvent::PairingLost { instance } => self.device_lost(instance),
            DiscoveryEvent::Resolved { .. } | DiscoveryEvent::Lost { .. } => {}
        }
    }

    // ----- transport events -----

    fn on_transport(&mut self, e: TransportEvent) {
        match e {
            TransportEvent::SessionUp(info) => self.on_session_up(*info),
            TransportEvent::SessionDown { peer, reason } => self.on_session_down(peer, reason),
            TransportEvent::Message { peer, msg_id, body } => self.on_message(peer, msg_id, body),
            TransportEvent::CapsChanged {
                peer,
                peer_caps,
                local_caps,
                ..
            } => {
                let Some(s) = self.sessions.get_mut(&peer) else {
                    return;
                };
                let before = s.may_browse();
                s.local_caps = local_caps;
                s.peer_caps = peer_caps;
                let changed = s.may_browse() != before;
                let caps = session_caps(&s.local_caps, &s.peer_caps);
                let limits = s.limits;
                let files = file_dirs(&s.local_caps, &s.peer_caps);
                let look = can_look(&s.local_caps, &s.peer_caps);
                let outs = self.engine.update_session(sync_id(&peer), caps, limits);
                self.exec(outs, Ctx::default());
                self.on_files(|f, now| {
                    let mut outs = f.caps_changed(peer, files, now);
                    outs.extend(f.set_look(peer, look, now));
                    outs
                });
                if changed {
                    self.status_dirty = true;
                    self.emit_peer(&peer);
                }
            }
            TransportEvent::FsRequest {
                peer,
                request,
                call,
            } => {
                // It may have been turned off since the request arrived; dropping the call refuses it.
                if !self.may_look(&peer) {
                    return;
                }
                let c = self.counters(peer);
                c.browse_requests += 1;
                c.last_browse_unix = Some(now_unix());
                self.status_dirty = true;
                self.log
                    .debug(format!("peer {peer} looks into the shared folders"));
                let folders = self.shared.shared();
                self.files
                    .sharing
                    .on_request(peer, request, &call, &folders);
            }
            TransportEvent::PullFinished {
                peer,
                transfer_id,
                result,
            } => {
                let data = match result {
                    PullResult::Ok(d) => Some(d),
                    // Hash or UTF-8 mismatch: hand the engine data that fails check 12, so it
                    // acks INVALID (not UNAVAILABLE, 05 §5.5). The size alone already differs.
                    PullResult::Invalid => {
                        self.log.warn(format!(
                            "pull {transfer_id} from peer {peer}: content does not match its hash"
                        ));
                        Some(Vec::new())
                    }
                    other => {
                        self.log
                            .debug(format!("pull {transfer_id} from peer {peer}: {other:?}"));
                        None
                    }
                };
                let t = self.time();
                let outs = self
                    .engine
                    .on_pull_result(sync_id(&peer), transfer_id, data, t);
                self.exec(outs, Ctx::default());
            }
            TransportEvent::PinFailure { peer, remote, kind } => {
                // Never changes trust (02 §2.6).
                self.pin_failures += 1;
                self.status_dirty = true;
                self.log.warn(format!(
                    "TLS pin check failed ({kind:?}) for {} at {remote}",
                    peer.map_or_else(|| "unknown key".to_owned(), |p| format!("peer {p}"))
                ));
                self.emit(Dispatch::Diag(DiagnosticEvent::PinFailure {
                    peer,
                    remote,
                    kind,
                }));
            }
        }
    }

    fn on_session_up(&mut self, info: SessionInfo) {
        let peer = info.peer;
        if !self.shared.table.contains(&peer) {
            // Removed meanwhile: the pin is gone, so this cannot last.
            if let Some(l) = &self.live {
                l.transport.close_session(peer, CloseCode::NoError);
            }
            return;
        }
        let now = now_unix();
        let hello_name = truncate_name(&info.hello.display_name);
        self.shared.table.update(&peer, |p| {
            p.unconfirmed = false; // the first successful session confirms (02 §2.4)
            p.last_seen = Some(now);
            if !hello_name.is_empty() && hello_name != p.name {
                p.name = hello_name.clone(); // 04 §4.3
            }
            p.kind = crate::store::device_kind(info.hello.kind);
        });
        self.save_peers();
        let now_s = now_unix();
        if info.dialable() {
            self.cache.record_success(peer, info.remote, now_s);
        }
        if self.cfg.loopback_dev && info.remote.ip().is_loopback() && info.we_dialed {
            let _ = self.cache.add_manual(Some(peer), info.remote, now_s);
        }
        self.cache_dirty = true;
        let caps = session_caps(&info.local_caps, &info.hello.caps);
        let limits = info.hello.limits;
        self.sessions.insert(
            peer,
            LiveSession {
                diag: SessionDiag {
                    peer,
                    remote: info.remote,
                    via: info.via,
                    we_dialed: info.we_dialed,
                    since_unix: now,
                },
                local_caps: info.local_caps.clone(),
                peer_caps: info.hello.caps.clone(),
                limits,
            },
        );
        self.counters(peer).sessions += 1;
        self.log.info(format!(
            "session up with peer {peer} at {} ({}, {})",
            info.remote,
            info.via,
            if info.we_dialed { "dialed" } else { "accepted" }
        ));
        // Our discovery key, once per session (04 §4.3, 06 §6.5).
        self.queue(
            peer,
            Outbound::Send(envelope::Body::DiscKey(DiscoveryKeyUpdate {
                disc_key: self.disc.current.as_bytes().to_vec(),
                epoch_start: self.disc.epoch_start,
            })),
        );
        let t = self.time();
        let outs = self.engine.peer_connected(sync_id(&peer), caps, limits, t);
        self.exec(outs, Ctx::default());
        let files = file_dirs(&info.local_caps, &info.hello.caps);
        let look = can_look(&info.local_caps, &info.hello.caps);
        self.on_files(|f, now| {
            let mut outs = f.session_up(peer, files, now);
            outs.extend(f.set_look(peer, look, now));
            outs
        });
        self.emit(Dispatch::Diag(DiagnosticEvent::SessionUp {
            peer,
            remote: info.remote,
            we_dialed: info.we_dialed,
        }));
        self.emit_peer(&peer);
    }

    fn on_session_down(&mut self, peer: DeviceId, reason: SessionEnd) {
        let had = self.sessions.remove(&peer).is_some();
        self.status_dirty = true;
        let outs = self.engine.peer_disconnected(&sync_id(&peer));
        self.exec(outs, Ctx::default());
        self.on_files(|f, _| {
            f.session_down(peer);
            Vec::new()
        });
        self.files.sharing.stop_peer(&peer);
        self.emit(Dispatch::Diag(DiagnosticEvent::SessionDown {
            peer,
            reason,
        }));
        if !self.shared.table.contains(&peer) {
            return;
        }
        self.log
            .info(format!("session with peer {peer} ended: {reason:?}"));
        if had && reason == SessionEnd::PeerClosed(CloseCode::Unpaired) {
            // Authenticated close on an established session: the peer removed us (02 §2.5).
            self.remove_peer(peer, RemovalReason::ByPeer);
            return;
        }
        let now = now_unix();
        self.shared.table.update(&peer, |p| p.last_seen = Some(now));
        self.emit_peer(&peer);
    }

    fn on_message(&mut self, peer: DeviceId, msg_id: u64, body: envelope::Body) {
        if !self.shared.table.contains(&peer) || !self.sessions.contains_key(&peer) {
            return;
        }
        let sid = sync_id(&peer);
        match body {
            envelope::Body::ClipOffer(o) => {
                self.counters(peer).offers_received += 1;
                let t = self.time();
                let outs = self.engine.on_offer(sid, &o, t);
                self.exec(
                    outs,
                    Ctx {
                        msg_id,
                        offer: Some(&o),
                    },
                );
            }
            envelope::Body::ClipAck(a) => {
                let t = self.time();
                let outs = self.engine.on_ack(sid, &a, t);
                self.exec(
                    outs,
                    Ctx {
                        msg_id,
                        offer: None,
                    },
                );
            }
            envelope::Body::ClipRequest(r) => {
                let t = self.time();
                let outs = self.engine.on_request(sid, &r, t);
                self.exec(
                    outs,
                    Ctx {
                        msg_id,
                        offer: None,
                    },
                );
            }
            envelope::Body::FileOffer(o) => {
                self.log.debug(format!(
                    "peer {peer} offers {} file(s), {} bytes",
                    o.files.len(),
                    o.files.iter().fold(0u64, |n, f| n.saturating_add(f.size))
                ));
                self.on_files(|f, now| f.on_offer(peer, msg_id, &o, now));
            }
            envelope::Body::FileAnswer(a) => self.on_files(|f, now| f.on_answer(peer, &a, now)),
            envelope::Body::FileRequest(r) => {
                self.on_files(|f, now| f.on_request(peer, msg_id, &r, now));
            }
            envelope::Body::FileDone(d) => self.on_files(|f, now| f.on_done(peer, &d, now)),
            envelope::Body::FileCancel(c) => self.on_files(|f, now| f.on_cancel(peer, &c, now)),
            envelope::Body::Unpair(_) => self.remove_peer(peer, RemovalReason::ByPeer),
            envelope::Body::DiscKey(u) => self.on_disc_key(peer, msg_id, u),
            envelope::Body::DeviceInfo(d) => {
                let now = Instant::now();
                if self
                    .info_update_at
                    .get(&peer)
                    .is_some_and(|t| now.duration_since(*t) < INFO_UPDATE_INTERVAL)
                {
                    return;
                }
                self.info_update_at.insert(peer, now);
                let name = truncate_name(&d.display_name);
                if name.is_empty() {
                    return;
                }
                let changed = self
                    .shared
                    .table
                    .update(&peer, |p| {
                        std::mem::replace(&mut p.name, name.clone()) != name
                    })
                    .unwrap_or(false);
                if changed {
                    self.save_peers();
                    self.emit_peer(&peer);
                }
            }
            // Errors not tied to a pull were logged by the transport; Hello, Ping, Pong and
            // CapabilityUpdate never reach this layer.
            _ => {}
        }
    }

    /// `DiscoveryKeyUpdate` (04 §4.3, 06 §6.5): ≤ 1/s per peer, a repeat changes nothing.
    fn on_disc_key(&mut self, peer: DeviceId, msg_id: u64, u: DiscoveryKeyUpdate) {
        let now = Instant::now();
        if self
            .disc_update_at
            .get(&peer)
            .is_some_and(|t| now.duration_since(*t) < DISC_UPDATE_INTERVAL)
        {
            self.disc_update_pending.insert(peer, (msg_id, u));
            return;
        }
        self.disc_update_at.insert(peer, now);
        let Some(key) = DiscKey::from_bytes(&u.disc_key) else {
            let err = nibble_proto::v1::Error {
                code: ErrorCode::BadRequest as i32,
                ref_msg_id: msg_id,
                detail: String::new(),
            };
            self.queue(peer, Outbound::Send(envelope::Body::Error(err)));
            return;
        };
        // A peer only rotates its own key; bound epoch_start so an overlap cannot last forever.
        let epoch = current_epoch();
        let epoch_start = u.epoch_start.clamp(epoch.saturating_sub(1), epoch + 2);
        let updated = self
            .shared
            .table
            .update(&peer, |p| match p.disc.as_mut() {
                Some(d) => d.apply_update(key.clone(), epoch_start).then(|| d.clone()),
                None => {
                    let d = PeerDiscKeys::new(peer, key.clone());
                    p.disc = Some(d.clone());
                    Some(d)
                }
            })
            .flatten();
        if let Some(d) = updated {
            if let Err(e) = self.disk.store_peer_disc(&d) {
                self.storage_problem(format!("discovery key of peer {peer}: {e}"));
            }
            self.log
                .debug(format!("peer {peer} has a new discovery key"));
            self.refresh_discovery_peers();
        }
    }

    // ----- time -----

    fn on_tick(&mut self) {
        let t = self.time();
        let outs = self.engine.tick(t);
        self.exec(outs, Ctx::default());
        self.on_files(Files::tick);
        let due: Vec<DeviceId> = self
            .disc_update_pending
            .keys()
            .filter(|p| {
                self.disc_update_at
                    .get(*p)
                    .is_none_or(|t| t.elapsed() >= DISC_UPDATE_INTERVAL)
            })
            .copied()
            .collect();
        for peer in due {
            if let Some((msg_id, u)) = self.disc_update_pending.remove(&peer) {
                self.on_disc_key(peer, msg_id, u);
            }
        }
        if self.last_slow_tick.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_slow_tick = Instant::now();
        // A change of network that the platform did not report.
        if self.started && self.seen {
            let network = network_signature(&*self.hooks);
            if network != self.network {
                self.network = network;
                self.seen = false;
            }
        }
        if self.removal_retry_at.is_some_and(|t| Instant::now() >= t) {
            self.retry_removals();
        }
        if self.sharing_unsaved {
            self.save_sharing();
        }
        let now = now_unix();
        let epoch = nibble_crypto::epoch_of(now);
        if epoch != self.last_epoch {
            self.last_epoch = epoch;
            // Our rotation took effect: drop the previous key, advertise the new one.
            if self.disc.prev.is_some() && epoch >= self.disc.epoch_start {
                self.disc.prev = None;
                if let Err(e) = self.disk.secrets.delete(keys::DISC_KEY_PREV) {
                    self.storage_problem(format!("disc key: {e}"));
                }
                self.advertise();
            }
            // Peers' overlaps ended.
            let mut changed = Vec::new();
            for p in self.shared.table.list() {
                if let Some(d) = p.disc.as_ref().filter(|d| d.previous.is_some()) {
                    let mut d = d.clone();
                    d.prune(epoch);
                    if d.previous.is_none() {
                        changed.push(d);
                    }
                }
            }
            for d in changed {
                let peer = d.peer;
                self.shared
                    .table
                    .update(&peer, |p| p.disc = Some(d.clone()));
                if let Err(e) = self.disk.store_peer_disc(&d) {
                    self.storage_problem(format!("discovery key of peer {peer}: {e}"));
                }
            }
            self.refresh_discovery_peers();
        }
        self.tick_discovery(now);
        self.save_cache();
    }
}

/// Waits (not for long) until the sockets of a closed transport are gone: the last tasks holding
/// them end a moment after it. So "silent" means that the port is closed, and opening again
/// gets the same one.
async fn released(addr: SocketAddr) {
    // Any other error (the address is gone with its network) means that nobody listens there.
    let in_use = |e: std::io::Error| e.kind() == std::io::ErrorKind::AddrInUse;
    for _ in 0..100 {
        if !std::net::UdpSocket::bind(addr).is_err_and(in_use)
            && !std::net::TcpListener::bind(addr).is_err_and(in_use)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tracing::warn!(port = addr.port(), "the port is still in use after closing");
}

#[cfg(unix)]
fn bind_hook(hooks: Arc<dyn PlatformHooks>) -> nibble_transport::BindHook {
    use std::os::fd::AsRawFd;
    Arc::new(move |s: &nibble_transport::socket2::Socket| {
        if hooks.bind_socket(s.as_raw_fd()) {
            Ok(())
        } else {
            Err(std::io::Error::other("the platform refused the socket"))
        }
    })
}

#[cfg(not(unix))]
fn bind_hook(hooks: Arc<dyn PlatformHooks>) -> nibble_transport::BindHook {
    Arc::new(move |_s: &nibble_transport::socket2::Socket| {
        if hooks.bind_socket(-1) {
            Ok(())
        } else {
            Err(std::io::Error::other("the platform refused the socket"))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_sync::{RecvMode, SendMode};

    /// SR2-12: an on-link global IPv6 address is offered, as the receive filter accepts it.
    #[test]
    fn listening_addrs_offer_on_link_global_ipv6() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let ifaces = [
            (ip("127.0.0.1"), 8),
            (ip("::1"), 128),
            (ip("192.168.1.5"), 24),
            (ip("2001:db8:1:2::5"), 64),
            (ip("fe80::5"), 64),
            // A public IPv4 LAN (on-link /24) counts too (03 §3.1).
            (ip("198.51.100.7"), 24),
            // Host prefixes say nothing about the link: not offered.
            (ip("2001:db8:ffff::9"), 128),
            (ip("203.0.113.9"), 32),
        ];
        let got = select_listening_addrs(&ifaces, 50_000, &[], false);
        let want: Vec<SocketAddr> = ["192.168.1.5", "198.51.100.7", "2001:db8:1:2::5"]
            .iter()
            .map(|a| SocketAddr::new(ip(a), 50_000))
            .collect();
        assert_eq!(got, want);
        // An extra prefix makes a host-prefix address local.
        let extra = ["203.0.113.0/24".parse().unwrap()];
        let got = select_listening_addrs(&ifaces, 1, &extra, false);
        assert!(got.contains(&SocketAddr::new(ip("203.0.113.9"), 1)));
        // Loopback only as the developer fallback.
        let lo = [(ip("127.0.0.1"), 8)];
        assert!(select_listening_addrs(&lo, 1, &[], false).is_empty());
        assert_eq!(
            select_listening_addrs(&lo, 1, &[], true),
            vec![SocketAddr::new(ip("127.0.0.1"), 1)]
        );
    }

    #[test]
    fn caps_follow_grants() {
        let both = caps_for(&PeerPolicy::default(), 0, None, None);
        assert_eq!(both.len(), 2);
        let images = caps_for(&PeerPolicy::default(), 100, None, None);
        assert_eq!(images.len(), 3);
        assert!(nibble_proto::message::check_caps(&images).is_ok());
        assert_eq!(session_caps(&images, &images).image.send_max, Some(100));
        assert!(!session_caps(&images, &both).clip_image());
        assert!(nibble_proto::message::check_caps(&both).is_ok());
        let off = caps_for(
            &PeerPolicy {
                send: SendMode::Never,
                recv: RecvMode::Never,
                ..PeerPolicy::default()
            },
            100,
            None,
            None,
        );
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].name, CAP_CLIP_PULL);
        let look = |share| caps_for(&PeerPolicy::default(), 0, None, Some(share));
        assert!(nibble_proto::message::check_caps(&look(true)).is_ok());
        assert!(can_look(&look(false), &look(true)));
        assert!(!can_look(&look(true), &look(false)));
        assert!(!can_look(&look(true), &both));
        let files = |a| caps_for(&PeerPolicy::default(), 0, Some(a), None);
        let (on, send) = (files(FileAccess::Ask), files(FileAccess::Off));
        assert!(nibble_proto::message::check_caps(&on).is_ok());
        assert_eq!(file_dirs(&on, &send), (false, true));
        assert_eq!(file_dirs(&send, &on), (true, false));
        assert_eq!(file_dirs(&on, &both), (false, false));
        let s = session_caps(&both, &both);
        assert!(s.send && s.recv && s.pull && !s.peer_accepts_sensitive);
        let s = session_caps(&off, &both);
        assert!(!s.clip_text());
    }

    /// Only a pairing lifts the restriction; the list of devices with a code then has its own finder.
    #[test]
    fn what_is_wanted_with_chosen_networks() {
        use ListenPolicy::*;
        let lan = || Some(vec!["lan0".to_owned()]);
        let w = |policy, seen, pairing, chosen| {
            let w = wanted(policy, seen, pairing, chosen, true);
            (w.open, w.browse, w.only, w.apart)
        };
        assert_eq!(w(Open, false, false, None), (true, false, None, false));
        assert_eq!(w(Open, false, false, lan()), (true, false, lan(), true));
        assert_eq!(w(Open, false, true, lan()), (true, false, None, true));
        let nowhere = Some(Vec::new());
        assert_eq!(
            w(Open, false, false, nowhere.clone()),
            (false, false, nowhere.clone(), true)
        );
        assert_eq!(w(Silent, true, true, nowhere), (true, false, None, true));
        // Paired devices are looked for on the chosen networks only.
        assert_eq!(
            w(OpenWhenSeen, false, false, lan()),
            (false, true, lan(), true)
        );
        assert_eq!(
            w(OpenWhenSeen, true, false, lan()),
            (true, false, lan(), true)
        );
        // The platform looks for both kinds separately.
        assert!(!wanted(Open, false, false, lan(), false).apart);
    }

    #[tokio::test]
    async fn an_address_that_is_gone_counts_as_released() {
        let start = Instant::now();
        released("192.0.2.1:50000".parse().unwrap()).await;
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn own_disc_advertises_previous_until_epoch_start() {
        let d = OwnDisc {
            current: DiscKey::generate(),
            prev: Some(DiscKey::generate()),
            epoch_start: 10,
        };
        assert_eq!(d.advertised(9), d.prev.as_ref().unwrap());
        assert_eq!(d.advertised(10), &d.current);
    }
}

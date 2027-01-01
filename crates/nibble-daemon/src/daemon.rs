// SPDX-License-Identifier: GPL-3.0-or-later
//! The daemon: core, clipboard glue, platform services and the D-Bus API wired together.
//!
//! Start order ([`run`]): data directory and settings → session bus connection → unlocking the
//! keyring, only if the marker says it holds the identity → secret store
//! (Secret Service or 0600 files) → identity-loss guard → notifier → network monitor →
//! `Core::new` with the interface-filter hooks → D-Bus object → bus name (`DoNotQueue`: a
//! second instance exits) → clipboard glue → `core.start()` → `READY=1` once the core
//! listens. SIGTERM/SIGINT: glue shutdown (the backend lets go of the selection), core stop,
//! name released.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use nibble_core::pairing::{InitiatorEvent, ResponderEvent, WindowEnd};
use nibble_core::{
    BindAddr, BrowseError, BrowseId, Buttons, ClearClip, Core, CoreConfig, CoreError, CoreListener,
    CoreStatus, DEFAULT_MAX_IMAGE_BYTES, DeviceId, DiagnosticEvent, DiscoveryMode, FileAccess,
    FileError, FileEvent, IpPrefix, ItemId, Listing, LocalFile, NoopNotifier, Notification,
    Notifier, PairingUpdate, PeerInfo, PeerState, Preview, RecvMode, RemoteClip, RemovalReason,
    SecretStore, SendMode, SharedFolder, TransferId, WaitingClip, WaitingKind,
};
use nibble_platform_linux::{DesktopNotifier, NetworkMonitor, SecretBackend};
use tokio::sync::{mpsc, oneshot, watch};
use zbus::OwnedVariant;
use zeroize::Zeroizing;

use crate::connect::SystemConnector;
use crate::dbus::{self, Access, BusUidLookup, DaemonIface, Signal};
use crate::dto::{
    DiagnosticsDto, PairingDeviceDto, PairingDto, PeerCountersDto, PeerDto, SessionDto,
    SettingsDto, TransferDto, WaitingDto, secs,
};
use crate::files;
use crate::glue::{
    BackendState, ClipSink, Connector, Glue, GlueEvent, GlueSettings, GlueStatus, RestartPolicy,
    SendNowError,
};
use crate::gui;
use crate::hooks::DaemonHooks;
use crate::settings::{self, BackendChoice, DaemonSettings, SettingsStore};
use crate::wheretosync::{self, NetworkSource, SavedNetwork, Seen, WhereToSync};

/// How long `StartFindingDevices` looks, if nobody calls it again: a client that goes away
/// must not leave it on.
const FINDING_TIME: Duration = Duration::from_secs(300);
/// Addresses taken from one `PairFromCode` call.
const MAX_CODE_ADDRS: usize = 8;
/// How long `OpenPairingWindow` and `OpenPairingCode` wait for the core.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the core may take to start before the daemon gives up.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// How often the network is looked at again while it matters ("where to sync"): a change that
/// netlink does not report, like a gateway's address becoming known.
const NETWORK_CHECK: Duration = Duration::from_secs(3);
/// How long the notifications of waiting copies get to close when the daemon stops.
const NOTIFY_CLOSE: Duration = Duration::from_millis(200);
/// How long the core may take to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the user has to unlock the keyring.
pub const UNLOCK_WAIT: Duration = Duration::from_secs(300);
/// How often systemd is asked for more start time meanwhile, and how much each time (the unit's
/// `TimeoutStartSec`).
const EXTEND_STEP: Duration = Duration::from_secs(10);
const EXTEND_BY_USEC: u32 = 30_000_000;

/// Exit status: generic failure.
pub const EXIT_FAILURE: u8 = 1;
/// Exit status: the data directory is used by another instance.
pub const EXIT_IN_USE: u8 = 3;
/// Exit status: the bus name is owned by another `nibbled`.
pub const EXIT_NAME_TAKEN: u8 = 4;
/// Exit status: the identity-loss guard refused to start (`EX_CONFIG`; the systemd unit
/// does not restart on it).
pub const EXIT_IDENTITY: u8 = 78;

/// Errors of the API operations (mapped to D-Bus errors in [`crate::dbus`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    /// The core is not running.
    #[error("the core is not running")]
    NotRunning,
    /// `Paused`: nothing is sent or received.
    #[error("Sync is off")]
    Paused,
    /// Not a valid pairing link.
    #[error("not a valid pairing link ({0})")]
    InvalidLink(&'static str),
    /// Our own link.
    #[error("this is this device's own pairing link")]
    OwnLink,
    /// Not a pairing code.
    #[error("not a pairing code (expected 8 digits)")]
    InvalidCode,
    /// Too many wrong codes: no code for a while.
    #[error("{0}")]
    PairingLocked(String),
    /// Pairing is busy.
    #[error("a pairing attempt is already running")]
    PairingBusy,
    /// No such peer.
    #[error("no such peer")]
    UnknownPeer,
    /// Not a valid address.
    #[error("not a valid address (expected host:port on a local network)")]
    InvalidAddress,
    /// A malformed argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// A setting is out of range.
    #[error("invalid setting: {0}")]
    InvalidSetting(String),
    /// The core did not answer in time.
    #[error("timed out")]
    Timeout,
    /// No clipboard backend.
    #[error("no clipboard backend is running")]
    NoClipboard,
    /// No waiting copy with that ID: taken, discarded, replaced or gone.
    #[error("It is no longer there")]
    UnknownClip,
    /// Refused (a reason for the user).
    #[error("{0}")]
    Refused(String),
    /// Anything else.
    #[error("{0}")]
    Failed(String),
}

impl From<CoreError> for DaemonError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::NotRunning => Self::NotRunning,
            CoreError::InvalidLink(k) => Self::InvalidLink(k),
            CoreError::OwnLink => Self::OwnLink,
            CoreError::InvalidCode => Self::InvalidCode,
            CoreError::PairingBusy => Self::PairingBusy,
            CoreError::UnknownPeer => Self::UnknownPeer,
            CoreError::UnknownClip => Self::UnknownClip,
            CoreError::InvalidAddress => Self::InvalidAddress,
            CoreError::InvalidSetting(s) => Self::InvalidSetting(s.into()),
            // The reason alone is a sentence for the user.
            CoreError::FileFolder(e @ (FileError::Hidden | FileError::NotWritable)) => {
                Self::InvalidSetting(e.to_string())
            }
            e @ CoreError::FileFolder(_) => Self::InvalidSetting(e.to_string()),
            e @ CoreError::FileCount => Self::InvalidArgument(e.to_string()),
            e => Self::Failed(e.to_string()),
        }
    }
}

impl From<SendNowError> for DaemonError {
    fn from(e: SendNowError) -> Self {
        match e {
            SendNowError::NoBackend => Self::NoClipboard,
            e => Self::Refused(e.to_string()),
        }
    }
}

fn take<T: TryFrom<OwnedVariant>>(
    m: &mut HashMap<String, OwnedVariant>,
    key: &str,
) -> Result<Option<T>, DaemonError> {
    match m.remove(key) {
        None => Ok(None),
        Some(v) => T::try_from(v)
            .map(Some)
            .map_err(|_| DaemonError::InvalidArgument(format!("{key}: wrong type"))),
    }
}

fn no_more(m: HashMap<String, OwnedVariant>) -> Result<(), DaemonError> {
    match m.keys().next() {
        None => Ok(()),
        Some(k) => Err(DaemonError::InvalidArgument(format!("unknown key {k:?}"))),
    }
}

/// A partial grants change (`SetPeerGrants`).
pub use nibble_core::PeerGrantsChange as GrantChanges;

/// A word of the dictionary as a mode; an unknown one is an error.
fn mode<T>(
    m: &mut HashMap<String, OwnedVariant>,
    key: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, DaemonError> {
    let word: Option<String> = take(m, key)?;
    word.map(|w| {
        parse(&w).ok_or_else(|| DaemonError::InvalidArgument(format!("{key}: unknown word {w:?}")))
    })
    .transpose()
}

/// [`GrantChanges`] from the D-Bus dictionary (unknown keys and wrong types are errors).
pub(crate) fn parse_grants(
    mut m: HashMap<String, OwnedVariant>,
) -> Result<GrantChanges, DaemonError> {
    let files: Option<String> = take(&mut m, "Files")?;
    let files = files
        .map(|f| {
            FileAccess::parse(&f)
                .ok_or_else(|| DaemonError::InvalidArgument(format!("Files: unknown word {f:?}")))
        })
        .transpose()?;
    let send = mode(&mut m, "Send", SendMode::parse)?;
    let recv = mode(&mut m, "Receive", RecvMode::parse)?;
    let g = GrantChanges {
        send,
        recv,
        send_sensitive: take(&mut m, "SendSensitive")?,
        recv_sensitive: take(&mut m, "ReceiveSensitive")?,
        files,
        browse: take(&mut m, "Browse")?,
    };
    no_more(m)?;
    Ok(g)
}

/// A partial settings change (`SetSettings`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsChange {
    /// `Name`.
    pub name: Option<String>,
    /// `ExtraLocalPrefixes`.
    pub extra_local_prefixes: Option<Vec<IpPrefix>>,
    /// `Paused`.
    pub paused: Option<bool>,
    /// `SyncSensitive`.
    pub sync_sensitive: Option<bool>,
    /// `TextCapBytes`.
    pub text_cap_bytes: Option<u32>,
    /// `SyncImages`.
    pub sync_images: Option<bool>,
    /// `Backend`.
    pub backend: Option<BackendChoice>,
    /// `Notifications`.
    pub notifications: Option<bool>,
    /// `NotificationText`.
    pub notification_text: Option<bool>,
    /// `Tray`.
    pub tray: Option<bool>,
    /// `StayStopped`.
    pub stay_stopped: Option<bool>,
    /// `SyncOn`.
    pub sync_on: Option<WhereToSync>,
    /// `FileFolder` (empty: the default).
    pub file_folder: Option<String>,
}

impl SettingsChange {
    /// From the D-Bus dictionary (unknown keys and wrong types are errors).
    pub fn parse(mut m: HashMap<String, OwnedVariant>) -> Result<Self, DaemonError> {
        let prefixes: Option<Vec<String>> = take(&mut m, "ExtraLocalPrefixes")?;
        let extra_local_prefixes = prefixes
            .map(|v| {
                v.iter()
                    .map(|p| {
                        p.parse::<IpPrefix>().map_err(|_| {
                            DaemonError::InvalidSetting(format!("{p:?} is not a CIDR prefix"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let backend: Option<String> = take(&mut m, "Backend")?;
        let backend = backend
            .map(|b| {
                BackendChoice::parse(&b)
                    .ok_or_else(|| DaemonError::InvalidSetting(format!("unknown backend {b:?}")))
            })
            .transpose()?;
        let sync_on: Option<String> = take(&mut m, "SyncOn")?;
        let sync_on = sync_on
            .map(|w| {
                WhereToSync::parse(&w).ok_or_else(|| {
                    DaemonError::InvalidSetting(format!("unknown choice {w:?} for SyncOn"))
                })
            })
            .transpose()?;
        let c = Self {
            sync_on,
            name: take(&mut m, "Name")?,
            extra_local_prefixes,
            paused: take(&mut m, "Paused")?,
            sync_sensitive: take(&mut m, "SyncSensitive")?,
            text_cap_bytes: take(&mut m, "TextCapBytes")?,
            sync_images: take(&mut m, "SyncImages")?,
            backend,
            notifications: take(&mut m, "Notifications")?,
            notification_text: take(&mut m, "NotificationText")?,
            tray: take(&mut m, "Tray")?,
            stay_stopped: take(&mut m, "StayStopped")?,
            file_folder: take(&mut m, "FileFolder")?,
        };
        no_more(m)?;
        Ok(c)
    }
}

/// The core's run state as the daemon reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreRun {
    /// `start()` was called.
    Starting,
    /// Listening.
    Running(std::net::SocketAddr),
    /// Running, but silent: nothing is bound ("where to sync"). Reported as `running`.
    Silent,
    /// Stopped.
    Stopped,
    /// Starting failed.
    Failed(String),
}

impl CoreRun {
    fn name(&self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running(_) | Self::Silent => "running",
            Self::Stopped => "stopped",
            Self::Failed(_) => "failed",
        }
    }
    fn detail(&self) -> String {
        match self {
            Self::Running(a) => a.to_string(),
            Self::Failed(e) => e.clone(),
            _ => String::new(),
        }
    }
}

/// A pairing link or code and its lifetime in seconds, or why the window did not open.
type WindowResult = Result<(Zeroizing<String>, u32), DaemonError>;

#[derive(Default)]
struct PairingCtl {
    /// The call that waits, and whether it is for a code.
    pending: Option<(bool, oneshot::Sender<WindowResult>)>,
    owner: Option<String>,
    /// Counts the `StartFindingDevices` and `StopFindingDevices` calls.
    finding: u64,
}

impl PairingCtl {
    fn answer(&mut self, code: bool, r: WindowResult) {
        if let Some((_, tx)) = self.pending.take_if(|(c, _)| *c == code) {
            let _ = tx.send(r);
        }
    }
}

/// A copy that waits, and its notification: dropping the sender takes it off the screen.
struct Waiting {
    id: ItemId,
    _withdraw: Option<oneshot::Sender<()>>,
}

/// Everything the D-Bus API and the dispatcher share.
pub struct Daemon {
    core: Arc<Core>,
    glue: Glue,
    hooks: Arc<DaemonHooks>,
    monitor: Option<Arc<NetworkMonitor>>,
    settings: Mutex<DaemonSettings>,
    store: SettingsStore,
    backend_choice: Arc<RwLock<BackendChoice>>,
    secret_backend: SecretBackend,
    status: watch::Sender<CoreRun>,
    pairing: Mutex<PairingCtl>,
    notifier: Arc<dyn Notifier>,
    /// Who waits for the answer to a look into a shared folder.
    browsing: Mutex<HashMap<BrowseId, oneshot::Sender<Result<Listing, BrowseError>>>>,
    /// Questions about files on the screen; dropping one takes it away.
    questions: Mutex<HashMap<TransferId, oneshot::Sender<()>>>,
    /// The copies that wait, by sender.
    waiting: Mutex<HashMap<DeviceId, Waiting>>,
    /// Copies the user took here: writing them is not news.
    taken: Mutex<HashSet<ItemId>>,
    /// For "Open folder" and for opening the window.
    bus: Option<zbus::Connection>,
    /// Bumped when peers or settings change (the tray redraws on it).
    changes: watch::Sender<()>,
    where_sync: WhereSync,
}

/// What "where to sync" needs besides the settings.
struct WhereSync {
    source: NetworkSource,
    seen: Seen,
    /// One evaluation at a time.
    lock: Mutex<()>,
}

/// A network as the API lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkEntry {
    /// The network.
    pub id: String,
    /// Its name (private).
    pub name: String,
    /// The interface that is on it (empty: we are not).
    pub interface: String,
    /// In the list of chosen networks.
    pub chosen: bool,
    /// We are on it now.
    pub current: bool,
}

/// Tell the hooks and return the policy for these settings, and whether an interface is on
/// another network than before.
///
/// `Paused` ("Sync" off) is silence, whatever "Where to sync" says: no session, no port, no files.
fn evaluate(
    w: &WhereSync,
    hooks: &DaemonHooks,
    s: &DaemonSettings,
) -> (nibble_core::ListenPolicy, bool, bool) {
    let current = match s.where_to_sync {
        WhereToSync::Every => Vec::new(),
        _ => (w.source.0)(),
    };
    let moved = w.seen.moved(&current);
    let mut ifaces: Vec<String> = hooks.interfaces().into_iter().map(|i| i.name).collect();
    ifaces.sort();
    ifaces.dedup();
    let d = wheretosync::decide(s.where_to_sync, &s.networks, &current, &ifaces);
    let changed = hooks.set_chosen(d.interfaces);
    let policy = if s.paused {
        nibble_core::ListenPolicy::Silent
    } else {
        d.policy
    };
    (policy, moved, changed)
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon").finish_non_exhaustive()
    }
}

/// The largest image synced; 0 when images are off.
fn max_image_bytes(s: &DaemonSettings) -> u64 {
    if s.sync_images {
        DEFAULT_MAX_IMAGE_BYTES
    } else {
        0
    }
}

fn glue_settings(s: &DaemonSettings) -> GlueSettings {
    GlueSettings {
        paused: s.paused,
        sync_sensitive: s.sync_sensitive,
        text_cap: s.text_cap_bytes as usize,
        image_cap: max_image_bytes(s) as usize,
    }
}

impl Daemon {
    /// The core.
    pub fn core(&self) -> &Core {
        &self.core
    }

    /// The glue.
    pub fn glue(&self) -> &Glue {
        &self.glue
    }

    /// The glue's status.
    pub fn glue_status(&self) -> GlueStatus {
        self.glue.status()
    }

    /// `starting`, `running`, `stopped` or `failed`.
    pub fn status_name(&self) -> &'static str {
        self.status.borrow().name()
    }

    /// The core run state.
    pub fn core_run(&self) -> watch::Receiver<CoreRun> {
        self.status.subscribe()
    }

    /// The bound port (0 while not listening).
    pub fn listening_port(&self) -> u16 {
        match &*self.status.borrow() {
            CoreRun::Running(a) => a.port(),
            _ => 0,
        }
    }

    /// Where peers can reach the endpoint: the bound address if it is a specific one, else
    /// every local (filtered) interface address of the bound family with the bound port.
    pub fn listening_addresses(&self) -> Vec<String> {
        let CoreRun::Running(a) = *self.status.borrow() else {
            return Vec::new();
        };
        if !a.ip().is_unspecified() {
            return vec![a.to_string()];
        }
        self.hooks
            .interfaces()
            .iter()
            .filter(|i| a.is_ipv6() || i.ip.is_ipv4())
            // A link-local IPv6 address needs a scope, which `ip:port` cannot carry.
            .filter(|i| !matches!(i.ip, std::net::IpAddr::V6(v6) if v6.is_unicast_link_local()))
            .map(|i| std::net::SocketAddr::new(i.ip, a.port()).to_string())
            .collect()
    }

    /// Fires when a peer changed or removed, or a setting changed.
    pub fn subscribe_changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// The `Tray` setting.
    pub fn tray_enabled(&self) -> bool {
        self.lock_settings().tray
    }

    /// Paused.
    pub fn paused(&self) -> bool {
        self.lock_settings().paused
    }

    fn lock_settings(&self) -> std::sync::MutexGuard<'_, DaemonSettings> {
        self.settings.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Apply "where to sync" to the settings and the network we are on now. Called at every
    /// change of either.
    pub fn apply_where(&self) {
        let _one = self
            .where_sync
            .lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let s = self.lock_settings().clone();
        let (policy, moved, _) = evaluate(&self.where_sync, &self.hooks, &s);
        self.core.set_listen_policy(policy);
        if moved {
            self.core.on_network(nibble_core::NetworkEvent::Moved);
        }
    }

    /// Why nothing is listening, although the core runs: `""` (it is not silent, or `Paused`
    /// says why), `waiting-for-device` or `network-not-chosen`.
    pub fn silent_reason(&self) -> &'static str {
        if *self.status.borrow() != CoreRun::Silent {
            return "";
        }
        let s = self.lock_settings();
        if s.paused {
            return "";
        }
        match s.where_to_sync {
            WhereToSync::Every => "",
            WhereToSync::Found => "waiting-for-device",
            WhereToSync::Chosen => "network-not-chosen",
        }
    }

    /// The networks we are on, then the other chosen ones.
    pub fn networks(&self) -> Vec<NetworkEntry> {
        let saved = self.lock_settings().networks.clone();
        let mut out: Vec<NetworkEntry> = (self.where_sync.source.0)()
            .into_iter()
            .map(|n| NetworkEntry {
                chosen: saved.iter().any(|s| s.id == n.id),
                id: n.id,
                name: n.name,
                interface: n.interface,
                current: true,
            })
            .collect();
        for s in saved {
            if !out.iter().any(|n| n.id == s.id) {
                out.push(NetworkEntry {
                    id: s.id,
                    name: s.name,
                    interface: String::new(),
                    chosen: true,
                    current: false,
                });
            }
        }
        out
    }

    /// Add a network we are on to the chosen ones.
    pub fn add_network(&self, id: &str) -> Result<(), DaemonError> {
        let n = (self.where_sync.source.0)()
            .into_iter()
            .find(|n| n.id == id)
            .ok_or_else(|| DaemonError::InvalidArgument("not a current network".into()))?;
        self.change_networks(|list| {
            if !list.iter().any(|s| s.id == n.id) {
                list.push(SavedNetwork {
                    id: n.id,
                    name: n.name,
                });
            }
            Ok(())
        })
    }

    /// Take a network off the chosen ones.
    pub fn remove_network(&self, id: &str) -> Result<(), DaemonError> {
        self.change_networks(|list| {
            let before = list.len();
            list.retain(|s| s.id != id);
            if list.len() == before {
                return Err(DaemonError::InvalidArgument("not a chosen network".into()));
            }
            Ok(())
        })
    }

    fn change_networks(
        &self,
        change: impl FnOnce(&mut Vec<SavedNetwork>) -> Result<(), DaemonError>,
    ) -> Result<(), DaemonError> {
        {
            let mut current = self.lock_settings();
            let mut d = current.clone();
            change(&mut d.networks)?;
            d.validate()
                .map_err(|e| DaemonError::InvalidSetting(e.into()))?;
            self.store
                .save(&d)
                .map_err(|e| DaemonError::Failed(format!("cannot save the settings: {e}")))?;
            *current = d;
        }
        self.apply_where();
        self.changes.send_replace(());
        Ok(())
    }

    /// One peer.
    pub fn peer(&self, id: &DeviceId) -> Result<PeerInfo, DaemonError> {
        self.core.peer(id).ok_or(DaemonError::UnknownPeer)
    }

    /// Open a pairing window and wait for its link, or with `code` for its 8-digit code.
    /// `owner` (the caller's unique bus name) receives renewed codes.
    pub async fn open_pairing_window(
        &self,
        owner: Option<String>,
        code: bool,
    ) -> Result<(Zeroizing<String>, u32), DaemonError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pairing.lock().unwrap_or_else(|p| p.into_inner());
            p.pending = Some((code, tx));
            p.owner = owner;
        }
        if code {
            self.core.open_pairing_code()?;
        } else {
            self.core.open_pairing_window()?;
        }
        match tokio::time::timeout(WINDOW_TIMEOUT, rx).await {
            Ok(Ok(Ok(r))) => Ok(r),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(DaemonError::Failed(
                "replaced by another call that opens a window".into(),
            )),
            Err(_) => Err(DaemonError::Timeout),
        }
    }

    /// Pair from a link; returns the handle of the attempt.
    pub fn pair_from_link(&self, link: &str) -> Result<u64, DaemonError> {
        Ok(self.core.pair_from_uri(link.trim())?.0)
    }

    /// Pair with the device at `addresses` that shows `code`; returns the handle.
    pub fn pair_from_code(&self, addresses: &[String], code: &str) -> Result<u64, DaemonError> {
        let addrs: Vec<SocketAddr> = addresses
            .iter()
            .take(MAX_CODE_ADDRS)
            .map(|a| a.trim().parse())
            .collect::<Result<_, _>>()
            .map_err(|_| DaemonError::InvalidAddress)?;
        Ok(self.core.pair_from_code(code, addrs)?.0)
    }

    /// Report the devices that show a code, for [`FINDING_TIME`] or until told to stop. Returns
    /// that time in seconds.
    pub fn find_devices(self: &Arc<Self>, on: bool) -> Result<u32, DaemonError> {
        let turn = {
            let mut p = self.pairing.lock().unwrap_or_else(|p| p.into_inner());
            p.finding += 1;
            p.finding
        };
        self.core.set_pairing_browsing(on)?;
        if on {
            let d = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(FINDING_TIME).await;
                let Some(d) = d.upgrade() else { return };
                let p = d.pairing.lock().unwrap_or_else(|p| p.into_inner());
                if p.finding == turn {
                    let _ = d.core.set_pairing_browsing(false);
                }
            });
        }
        Ok(crate::dto::secs(FINDING_TIME))
    }

    /// Unpair.
    pub fn unpair(&self, id: &DeviceId) -> Result<(), DaemonError> {
        Ok(self.core.unpair(id)?)
    }

    /// Change a peer's grants.
    pub fn set_peer_grants(&self, id: &DeviceId, c: GrantChanges) -> Result<(), DaemonError> {
        Ok(self.core.change_peer_grants(id, c)?)
    }

    /// Send files, by absolute path.
    pub fn send_files(
        &self,
        peer: &DeviceId,
        paths: Vec<String>,
    ) -> Result<TransferId, DaemonError> {
        self.check_on()?;
        if paths.iter().any(|p| !p.starts_with('/')) {
            return Err(DaemonError::InvalidArgument(
                "a path is not absolute".into(),
            ));
        }
        let files = paths
            .into_iter()
            .map(|p| Arc::new(LocalFile::new(p)) as _)
            .collect();
        Ok(self.core.send_files(peer, files)?)
    }

    /// Share a folder, by absolute path. Blocks while it is looked at.
    pub fn share_folder(&self, path: &str) -> Result<SharedFolder, DaemonError> {
        let shared = self.core.share_folder(path);
        shared.map_err(|e| DaemonError::Refused(e.to_string()))
    }

    /// Look into the shared folders of a peer and wait for its answer (a minute at most).
    pub async fn browse(
        &self,
        peer: &DeviceId,
        folder: u32,
        path: Vec<String>,
    ) -> Result<Listing, DaemonError> {
        self.check_on()?;
        let (tx, rx) = oneshot::channel();
        {
            // Locked first, so that the answer cannot come before we wait for it.
            let mut browsing = self.browsing.lock().unwrap_or_else(|p| p.into_inner());
            browsing.insert(self.core.browse(peer, folder, path)?, tx);
        }
        rx.await
            .map_err(|_| DaemonError::NotRunning)?
            .map_err(|e| DaemonError::Refused(e.to_string()))
    }

    /// The settings (core and daemon).
    pub fn settings(&self) -> SettingsDto {
        let core = self.core.settings();
        let d = self.lock_settings().clone();
        SettingsDto {
            name: core.name,
            extra_local_prefixes: core
                .extra_local_prefixes
                .iter()
                .map(ToString::to_string)
                .collect(),
            paused: d.paused,
            sync_sensitive: d.sync_sensitive,
            text_cap_bytes: d.text_cap_bytes,
            sync_images: d.sync_images,
            backend: d.backend.as_str().into(),
            notifications: d.notifications,
            notification_text: d.notification_text,
            tray: d.tray,
            stay_stopped: d.stay_stopped,
            sync_on: d.where_to_sync.as_str().into(),
            file_folder: self.core.file_folder().unwrap_or_default(),
        }
    }

    /// Apply a settings change: validated first, then core and daemon settings.
    pub fn set_settings(&self, c: SettingsChange) -> Result<(), DaemonError> {
        let mut core = self.core.settings();
        let core_changed = c.name.is_some() || c.extra_local_prefixes.is_some();
        if let Some(n) = &c.name {
            core.name = n.clone();
        }
        if let Some(p) = &c.extra_local_prefixes {
            core.extra_local_prefixes = p.clone();
        }
        let mut d = self.lock_settings().clone();
        let old = d.clone();
        if let Some(v) = c.paused {
            d.paused = v;
        }
        if let Some(v) = c.sync_sensitive {
            d.sync_sensitive = v;
        }
        if let Some(v) = c.text_cap_bytes {
            d.text_cap_bytes = v;
        }
        if let Some(v) = c.sync_images {
            d.sync_images = v;
        }
        if let Some(v) = c.backend {
            d.backend = v;
        }
        if let Some(v) = c.notifications {
            d.notifications = v;
        }
        if let Some(v) = c.notification_text {
            d.notification_text = v;
        }
        if let Some(v) = c.tray {
            d.tray = v;
        }
        if let Some(v) = c.stay_stopped {
            d.stay_stopped = v;
        }
        if let Some(v) = c.sync_on {
            d.where_to_sync = v;
        }
        d.validate()
            .map_err(|e| DaemonError::InvalidSetting(e.into()))?;
        if let Some(f) = c.file_folder {
            // The first thing that can fail, so that nothing has changed then.
            self.core
                .set_file_folder(Some(f).filter(|f| !f.is_empty()))?;
        }
        if core_changed {
            // The filter must know the new prefixes before the core re-reads its scope.
            let before = self.core.settings().extra_local_prefixes;
            self.hooks
                .set_extra_prefixes(core.extra_local_prefixes.clone());
            if let Err(e) = self.core.set_settings(core) {
                self.hooks.set_extra_prefixes(before);
                return Err(e.into());
            }
        }
        if d != old {
            self.store
                .save(&d)
                .map_err(|e| DaemonError::Failed(format!("saving settings: {e}")))?;
            *self.lock_settings() = d.clone();
            if d.sync_images != old.sync_images {
                self.core.set_max_image_bytes(max_image_bytes(&d));
            }
            self.glue.set_settings(glue_settings(&d));
            if d.paused && !old.paused {
                self.core.discard_waiting_clips();
            }
            if d.backend != old.backend {
                *self
                    .backend_choice
                    .write()
                    .unwrap_or_else(|p| p.into_inner()) = d.backend;
                self.glue.reconnect();
            }
        }
        // The choice, or the prefixes that readmit an interface, may have changed.
        self.apply_where();
        self.changes.send_replace(());
        Ok(())
    }

    /// Drop the clipboard backend and connect again now (after a denied portal consent, a
    /// backend that said not to retry, or to force detection).
    pub fn retry_backend(&self) {
        self.glue.reconnect();
    }

    /// Remember over a restart whether the user stopped the sharing.
    fn set_sharing_stopped(&self, stopped: bool) {
        let mut settings = self.lock_settings();
        if settings.sharing_stopped == stopped {
            return;
        }
        settings.sharing_stopped = stopped;
        if let Err(e) = self.store.save(&settings) {
            tracing::warn!(error = %e, "saving settings");
        }
    }

    /// Pause or resume.
    pub fn set_paused(&self, paused: bool) -> Result<(), DaemonError> {
        self.set_settings(SettingsChange {
            paused: Some(paused),
            ..SettingsChange::default()
        })
    }

    /// Refuses what needs another device while "Sync" is off.
    pub(crate) fn check_on(&self) -> Result<(), DaemonError> {
        if self.paused() {
            return Err(DaemonError::Paused);
        }
        Ok(())
    }

    /// The received copies that wait, the oldest first.
    pub fn waiting_clips(&self) -> Vec<WaitingDto> {
        let list = self.core.waiting_clips();
        list.iter().map(WaitingDto::from).collect()
    }

    fn waiting_clip(&self, id: &str) -> Result<WaitingClip, DaemonError> {
        let mut list = self.core.waiting_clips().into_iter();
        list.find(|w| w.id.to_string() == id)
            .ok_or(DaemonError::UnknownClip)
    }

    /// A waiting copy whose content may be shown.
    fn shown_clip(&self, id: &str) -> Result<WaitingClip, DaemonError> {
        let w = self.waiting_clip(id)?;
        if w.sensitive {
            return Err(DaemonError::Refused("a password is not shown".into()));
        }
        Ok(w)
    }

    /// The text of a waiting copy. Private: for the window only, never logged.
    pub fn waiting_text(&self, id: &str) -> Result<String, DaemonError> {
        let w = self.shown_clip(id)?;
        let text = w.text().map(str::to_owned);
        text.ok_or_else(|| DaemonError::InvalidArgument("not a text".into()))
    }

    /// The bytes of a waiting picture.
    pub fn waiting_image(&self, id: &str) -> Result<Vec<u8>, DaemonError> {
        let w = self.shown_clip(id)?;
        let image = w.image().map(<[u8]>::to_vec);
        image.ok_or_else(|| DaemonError::InvalidArgument("not a picture".into()))
    }

    /// Put a waiting copy on the clipboard. It stays where it is if that cannot work now.
    pub fn take_clip(&self, id: &str) -> Result<(), DaemonError> {
        let w = self.waiting_clip(id)?;
        self.check_on()?;
        if self.glue.status().state != BackendState::Running {
            return Err(DaemonError::NoClipboard);
        }
        self.taken
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(w.id);
        Ok(self.core.take_clip(w.id)?)
    }

    /// Forget a waiting copy.
    pub fn discard_clip(&self, id: &str) -> Result<(), DaemonError> {
        let w = self.waiting_clip(id)?;
        Ok(self.core.discard_clip(w.id)?)
    }

    /// A connected device takes what is sent by hand.
    pub fn anyone_to_send_to(&self) -> bool {
        let peers = self.core.peers();
        peers
            .iter()
            .any(|p| p.state == PeerState::Connected && p.grants.send.is_on())
    }

    /// "Copy" or "Discard" of the notification of item `id`: nothing else, also not a newer one.
    fn answer_waiting(&self, id: &str, take: bool) {
        let done = if take {
            self.take_clip(id)
        } else {
            self.discard_clip(id)
        };
        let gone = match done {
            // Sync was switched off meanwhile, which drops what waits.
            Err(DaemonError::UnknownClip | DaemonError::Paused) => true,
            Err(DaemonError::NoClipboard) => false,
            _ => return,
        };
        self.notify(Notification::ClipNotTaken { gone });
    }

    /// Read the clipboard and send it.
    pub async fn send_clipboard_now(&self) -> Result<(), DaemonError> {
        self.check_on()?;
        if !self.core.is_running() {
            return Err(DaemonError::NotRunning);
        }
        Ok(self.glue.send_now().await?)
    }

    /// The diagnostics snapshot.
    pub fn diagnostics(&self) -> DiagnosticsDto {
        let d = self.core.diagnostics();
        let g = self.glue.status();
        let c = g.counters;
        let t = d.transport;
        let (store, reason) = match &self.secret_backend {
            SecretBackend::SecretService => ("secret-service", String::new()),
            SecretBackend::File { reason } => ("file", reason.clone()),
        };
        DiagnosticsDto {
            version: env!("CARGO_PKG_VERSION").into(),
            running: d.running,
            status: self.status_name().into(),
            silent: self.silent_reason().into(),
            local_address: d.local_addr.map(|a| a.to_string()).unwrap_or_default(),
            listening_port: d.local_addr.map_or(0, |a| a.port()),
            per_install_port: d.per_install_port,
            tcp_listening: d.tcp_listening,
            sessions: d.sessions.iter().map(SessionDto::from).collect(),
            peer_counters: d
                .peers
                .iter()
                .map(|(id, pc)| PeerCountersDto {
                    peer: id.to_string(),
                    counters: HashMap::from([
                        ("OffersSent".into(), pc.offers_sent),
                        ("OffersReceived".into(), pc.offers_received),
                        ("ForeignOffers".into(), pc.foreign_offers),
                        ("Applied".into(), pc.applied),
                        ("PullsServed".into(), pc.pulls_served),
                        ("PullsStarted".into(), pc.pulls_started),
                        ("Sessions".into(), pc.sessions),
                        ("BrowseRequests".into(), pc.browse_requests),
                        ("LastBrowse".into(), pc.last_browse_unix.unwrap_or(0)),
                    ]),
                })
                .collect(),
            local_items: d.local_items,
            pin_failures: d.pin_failures,
            last_errors: d.last_errors,
            transport: HashMap::from([
                ("DroppedDatagrams".into(), t.dropped_datagrams),
                ("DroppedAttempts".into(), t.dropped_attempts),
                ("Retries".into(), t.retries),
                ("InboundInflight".into(), t.inbound_inflight as u64),
                ("HandshakeTimeouts".into(), t.handshake_timeouts),
                ("Unauthorized".into(), t.unauthorized),
                ("PairingRefused".into(), t.pairing_refused),
                ("TcpDialed".into(), t.tcp_dialed),
                ("TcpAccepted".into(), t.tcp_accepted),
                ("TcpRefused".into(), t.tcp_refused),
            ]),
            backend: g.backend.unwrap_or_default(),
            backend_state: g.state.as_str().into(),
            backend_degraded: g.degraded,
            backend_error: g.last_error.unwrap_or_default(),
            clipboard: HashMap::from([
                ("Captured".into(), c.captured),
                ("RejectedByCore".into(), c.rejected_by_core),
                ("SkippedSensitive".into(), c.skipped_sensitive),
                ("EchoMarker".into(), c.echo_marker),
                ("EchoHash".into(), c.echo_hash),
                ("DuplicateSkipped".into(), c.duplicate_skipped),
                ("TooLarge".into(), c.too_large),
                ("ChangedDuringRead".into(), c.changed_during_read),
                ("IgnoredPaused".into(), c.ignored_paused),
                ("Applied".into(), c.applied),
                ("DroppedPaused".into(), c.dropped_paused),
                ("ApplyFailed".into(), c.apply_failed),
                ("Cleared".into(), c.cleared),
                ("Restarts".into(), c.restarts),
                ("BackendFaults".into(), c.backend_faults),
            ]),
            paused: g.paused,
            secret_store: store.into(),
            secret_store_reason: reason,
            network_monitor: self.monitor.is_some(),
            listening_addresses: self.listening_addresses(),
            interface_filter: self.hooks.filtering(),
            interfaces: self
                .hooks
                .interfaces()
                .iter()
                .map(|a| format!("{} {}/{}", a.name, a.ip, a.prefix_len))
                .collect(),
        }
    }

    fn notify(&self, n: Notification) {
        if self.lock_settings().notifications {
            self.notifier.notify(n);
        }
    }
}

// ----- events -----

/// How long the sharing must be stopped before that is remembered: at a logout GNOME ends it too,
/// just before the daemon has to go.
const STOP_HOLDS: Duration = Duration::from_secs(3);

/// Keep [`DaemonSettings::sharing_stopped`] as the glue reports it.
async fn watch_sharing(d: Arc<Daemon>) {
    let mut glue = d.glue.subscribe();
    loop {
        let state = glue.borrow_and_update().state;
        match state {
            BackendState::Running => d.set_sharing_stopped(false),
            BackendState::Stopped => {
                let changed = glue.wait_for(|s| s.state != BackendState::Stopped);
                match tokio::time::timeout(STOP_HOLDS, changed).await {
                    Ok(Ok(_)) => continue,
                    Ok(Err(_)) => return,
                    Err(_) => d.set_sharing_stopped(true),
                }
            }
            _ => {}
        }
        if glue.wait_for(|s| s.state != state).await.is_err() {
            return;
        }
    }
}

/// Look at the network again now and then while the choice depends on it.
async fn watch_network(d: Arc<Daemon>, signals: mpsc::UnboundedSender<Signal>) {
    let mut every = tokio::time::interval(NETWORK_CHECK);
    let mut last = Vec::new();
    loop {
        every.tick().await;
        if d.lock_settings().where_to_sync == WhereToSync::Every {
            continue;
        }
        let daemon = d.clone();
        let Ok(now) = tokio::task::spawn_blocking(move || {
            daemon.apply_where();
            daemon.networks()
        })
        .await
        else {
            return;
        };
        // The window shows the current network.
        if now != last {
            last = now;
            d.changes.send_replace(());
            let _ = signals.send(Signal::Properties);
        }
    }
}

/// Core callbacks, forwarded from the `nibble-events` thread.
#[derive(Debug)]
pub enum CoreEvent {
    /// `on_remote_clip`.
    Clip(RemoteClip),
    /// `on_clear_clip`.
    Clear(ClearClip),
    /// `on_peer_state`.
    Peer(PeerInfo),
    /// `on_peer_removed`.
    Removed(DeviceId, RemovalReason),
    /// `on_pairing`.
    Pairing(PairingUpdate),
    /// `on_status`.
    Status(CoreStatus),
    /// `on_diagnostic`.
    Diag(DiagnosticEvent),
    /// `on_files`.
    Files(FileEvent),
    /// `on_waiting_clips`.
    Waiting(Vec<WaitingClip>),
    /// `on_browsed`.
    Browsed(BrowseId, Result<Listing, BrowseError>),
}

/// The [`CoreListener`] of the daemon: everything into one channel.
#[derive(Debug, Clone)]
pub struct Forward(pub mpsc::UnboundedSender<CoreEvent>);

impl CoreListener for Forward {
    fn on_remote_clip(&self, clip: RemoteClip) {
        let _ = self.0.send(CoreEvent::Clip(clip));
    }
    fn on_clear_clip(&self, clear: ClearClip) {
        let _ = self.0.send(CoreEvent::Clear(clear));
    }
    fn on_waiting_clips(&self, clips: Vec<WaitingClip>) {
        let _ = self.0.send(CoreEvent::Waiting(clips));
    }
    fn on_peer_state(&self, peer: PeerInfo) {
        let _ = self.0.send(CoreEvent::Peer(peer));
    }
    fn on_peer_removed(&self, peer: DeviceId, reason: RemovalReason) {
        let _ = self.0.send(CoreEvent::Removed(peer, reason));
    }
    fn on_pairing(&self, update: PairingUpdate) {
        let _ = self.0.send(CoreEvent::Pairing(update));
    }
    fn on_status(&self, status: CoreStatus) {
        let _ = self.0.send(CoreEvent::Status(status));
    }
    fn on_diagnostic(&self, event: DiagnosticEvent) {
        let _ = self.0.send(CoreEvent::Diag(event));
    }
    fn on_files(&self, event: FileEvent) {
        let _ = self.0.send(CoreEvent::Files(event));
    }
    fn on_browsed(&self, id: BrowseId, result: Result<Listing, BrowseError>) {
        let _ = self.0.send(CoreEvent::Browsed(id, result));
    }
}

fn status_signal(r: &CoreRun) -> Signal {
    Signal::Status {
        status: r.name().into(),
        detail: r.detail(),
    }
}

/// Route core and glue events: clipboard writes, notifications, D-Bus signals.
async fn dispatch(
    d: Arc<Daemon>,
    mut core_rx: mpsc::UnboundedReceiver<CoreEvent>,
    mut glue_rx: mpsc::UnboundedReceiver<GlueEvent>,
    signals: mpsc::UnboundedSender<Signal>,
) {
    let mut glue_status = d.glue.subscribe();
    let mut last = {
        let s = glue_status.borrow();
        (s.state, s.backend.clone(), s.paused)
    };
    loop {
        tokio::select! {
            ev = core_rx.recv() => match ev {
                Some(ev) => on_core_event(&d, ev, &signals),
                None => return,
            },
            ev = glue_rx.recv() => match ev {
                Some(GlueEvent::Applied { id, from }) => {
                    let taken = d.taken.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                    if !taken {
                        let name = d.core.peer(&from).map(|p| p.name).unwrap_or_default();
                        d.notify(Notification::ClipReceived { peer_name: name });
                    }
                    let _ = signals.send(Signal::Activity {
                        direction: "received",
                        peer: from.to_string(),
                        item: id.to_string(),
                    });
                }
                Some(GlueEvent::Captured { .. }) => {}
                None => {}
            },
            r = glue_status.changed() => {
                if r.is_err() {
                    continue;
                }
                let now = {
                    let s = glue_status.borrow();
                    (s.state, s.backend.clone(), s.paused)
                };
                if now != last {
                    last = now;
                    let _ = signals.send(status_signal(&d.status.borrow()));
                }
            }
        }
    }
}

fn on_core_event(d: &Arc<Daemon>, ev: CoreEvent, signals: &mpsc::UnboundedSender<Signal>) {
    match ev {
        CoreEvent::Clip(c) => d.glue.remote_clip(c),
        CoreEvent::Clear(c) => d.glue.clear_clip(c),
        CoreEvent::Peer(p) => {
            if !p.grants.recv.is_on() {
                d.glue.forget_from(p.id);
            }
            d.changes.send_replace(());
            let _ = signals.send(Signal::PeerChanged(PeerDto::from(&p)));
        }
        CoreEvent::Removed(id, why) => {
            d.glue.forget_from(id);
            d.changes.send_replace(());
            let _ = signals.send(Signal::PeerRemoved(id, why));
        }
        CoreEvent::Status(s) => {
            let r = match s {
                CoreStatus::Started { local_addr, .. } => CoreRun::Running(local_addr),
                CoreStatus::StartFailed { error } => CoreRun::Failed(error),
                CoreStatus::Silent => CoreRun::Silent,
                CoreStatus::Stopped => CoreRun::Stopped,
            };
            let _ = signals.send(status_signal(&r));
            d.status.send_replace(r);
        }
        CoreEvent::Diag(DiagnosticEvent::Sync(nibble_sync::Event::LocalItemCreated {
            id, ..
        })) => {
            let id = nibble_core::ItemId::from(id);
            let _ = signals.send(Signal::Activity {
                direction: "sent",
                peer: String::new(),
                item: id.to_string(),
            });
        }
        CoreEvent::Diag(_) => {}
        CoreEvent::Pairing(u) => on_pairing(d, u, signals),
        CoreEvent::Files(e) => on_files(d, e, signals),
        CoreEvent::Waiting(list) => on_waiting(d, &list, signals),
        CoreEvent::Browsed(id, r) => {
            let mut browsing = d.browsing.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(asked) = browsing.remove(&id) {
                let _ = asked.send(r);
            }
        }
    }
}

/// One notification for each copy that waits; those of the ones that went are taken away.
fn on_waiting(d: &Arc<Daemon>, list: &[WaitingClip], signals: &mpsc::UnboundedSender<Signal>) {
    let _ = signals.send(Signal::Waiting);
    let settings = d.lock_settings().clone();
    // A device can connect while "Sync" is off, when another one is being paired.
    let list = if settings.paused && !list.is_empty() {
        d.core.discard_waiting_clips();
        &[]
    } else {
        list
    };
    let mut shown = d.waiting.lock().unwrap_or_else(|p| p.into_inner());
    shown.retain(|from, s| list.iter().any(|w| w.from == *from && w.id == s.id));
    for w in list {
        if shown.contains_key(&w.from) {
            continue;
        }
        let withdraw = settings
            .notifications
            .then(|| show_waiting(d, w, settings.notification_text));
        shown.insert(
            w.from,
            Waiting {
                id: w.id,
                _withdraw: withdraw,
            },
        );
    }
}

/// The notification of a waiting copy; dropping what is returned takes it away.
fn show_waiting(d: &Arc<Daemon>, w: &WaitingClip, with_text: bool) -> oneshot::Sender<()> {
    let (shown, withdraw) = oneshot::channel();
    let kind = match (w.sensitive, w.image_format()) {
        (true, _) => WaitingKind::Password,
        (false, Some(_)) => WaitingKind::Picture,
        (false, None) => WaitingKind::Text,
    };
    // All of it: the notifier cuts it and marks that.
    let preview = w
        .text()
        .filter(|_| with_text && kind == WaitingKind::Text)
        .map(|t| Preview(t.into()));
    let n = Notification::ClipWaiting {
        peer_name: d.core.peer(&w.from).map(|p| p.name).unwrap_or_default(),
        kind,
        size: w.size(),
        preview,
    };
    let (daemon, id) = (Arc::downgrade(d), w.id.to_string());
    let (bus, rt) = (d.bus.clone(), tokio::runtime::Handle::current());
    let buttons = Buttons {
        labels: &["Copy", "Discard"],
        pressed: Box::new(move |i| {
            if let Some(d) = daemon.upgrade() {
                d.answer_waiting(&id, i == 0);
            }
        }),
        clicked: Some(Box::new(move || {
            rt.spawn(async move { gui::open_gui(bus.as_ref(), None).await });
        })),
        withdraw: Some(withdraw),
    };
    d.notifier.notify_with(n, buttons);
    shown
}

fn on_files(d: &Arc<Daemon>, e: FileEvent, signals: &mpsc::UnboundedSender<Signal>) {
    let (FileEvent::Asked(t) | FileEvent::Progress(t) | FileEvent::Ended(t)) = &e;
    let _ = signals.send(Signal::Files(TransferDto::from(t)));
    let mut questions = d.questions.lock().unwrap_or_else(|p| p.into_inner());
    // Whatever comes after the question: it was answered or is over.
    questions.remove(&t.id);
    if !d.lock_settings().notifications {
        return;
    }
    let peer = t.peer;
    let name = || d.core.peer(&peer).map(|p| p.name).unwrap_or_default();
    match e {
        FileEvent::Asked(t) => {
            let (shown, withdraw) = oneshot::channel();
            questions.insert(t.id, shown);
            let daemon = Arc::downgrade(d);
            let n = Notification::FilesAsked {
                id: t.id,
                peer_name: name(),
                names: t.names,
                total_bytes: t.total_bytes,
            };
            let buttons = Buttons {
                labels: &["Accept", "Decline"],
                pressed: Box::new(move |i| {
                    if let Some(d) = daemon.upgrade() {
                        d.core.answer_files(t.id, i == 0);
                    }
                }),
                clicked: None,
                withdraw: Some(withdraw),
            };
            d.notifier.notify_with(n, buttons);
        }
        FileEvent::Progress(_) => {}
        FileEvent::Ended(t) if t.incoming => {
            let Some(n) = files::ended(&t, name()) else {
                return;
            };
            match (&d.bus, t.folder) {
                (Some(bus), Some(folder)) if matches!(n, Notification::FilesReceived { .. }) => {
                    let (bus, rt) = (bus.clone(), tokio::runtime::Handle::current());
                    let notifier = d.notifier.clone();
                    let buttons = Buttons {
                        labels: &["Open folder"],
                        pressed: Box::new(move |_| {
                            rt.spawn(async move {
                                if !files::open_folder(bus, folder.clone()).await {
                                    notifier.notify(Notification::FolderNotOpened { folder });
                                }
                            });
                        }),
                        clicked: None,
                        withdraw: None,
                    };
                    d.notifier.notify_with(n, buttons);
                }
                _ => d.notifier.notify(n),
            }
        }
        FileEvent::Ended(_) => {}
    }
}

fn on_pairing(d: &Daemon, u: PairingUpdate, signals: &mpsc::UnboundedSender<Signal>) {
    let mut p = d.pairing.lock().unwrap_or_else(|p| p.into_inner());
    match &u {
        PairingUpdate::WindowOpened { uri, expires_in } => {
            let link = Zeroizing::new(uri.expose().to_owned());
            p.answer(false, Ok((link, secs(*expires_in))));
        }
        PairingUpdate::Code {
            code,
            expires_in,
            renewed,
            ..
        } => {
            let (code, expires_in) = (code.to_display(), secs(*expires_in));
            if !renewed {
                p.answer(true, Ok((code, expires_in)));
            } else if let Some(to) = p.owner.clone() {
                let _ = signals.send(Signal::PairingCode {
                    to,
                    code,
                    expires_in,
                });
            }
        }
        PairingUpdate::WindowFailed { error, retry_in } => {
            // Only a code is ever locked.
            let (code, e) = match retry_in {
                Some(_) => (true, DaemonError::PairingLocked(error.clone())),
                None => (
                    p.pending.as_ref().is_some_and(|(c, _)| *c),
                    DaemonError::Failed(error.clone()),
                ),
            };
            p.answer(code, Err(e));
        }
        PairingUpdate::DeviceFound(d) => {
            let _ = signals.send(Signal::DeviceFound(PairingDeviceDto::from(d)));
        }
        PairingUpdate::DeviceLost { instance } => {
            let _ = signals.send(Signal::DeviceLost(instance.to_string()));
        }
        // A replaced window: the owner is already the one of the new window.
        PairingUpdate::Responder(ResponderEvent::WindowClosed { reason, .. })
            if *reason != WindowEnd::Replaced =>
        {
            p.owner = None;
        }
        PairingUpdate::Responder(ResponderEvent::Paired { info, .. })
        | PairingUpdate::Initiator {
            event: InitiatorEvent::Finished(Ok(info)),
            ..
        } => d.notify(Notification::PairingSucceeded {
            peer_name: info.peer.name.clone(),
        }),
        PairingUpdate::Responder(ResponderEvent::Failed { .. })
        | PairingUpdate::Initiator {
            event: InitiatorEvent::Finished(Err(_)),
            ..
        } => d.notify(Notification::PairingFailed { peer_name: None }),
        _ => {}
    }
    drop(p);
    if let Some(dto) = PairingDto::from_update(&u) {
        let _ = signals.send(Signal::Pairing(dto));
    }
}

// ----- start-up -----

/// What `nibbled` is told on the command line.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// State root (default: the XDG data directory).
    pub data_dir: Option<PathBuf>,
    /// Backend for this run (default: the setting).
    pub backend: Option<BackendChoice>,
    /// Do not use D-Bus at all (no API, no single-instance name).
    pub no_dbus: bool,
    /// Session bus address (default: `DBUS_SESSION_BUS_ADDRESS`).
    pub session_bus_address: Option<String>,
    /// No desktop notifications.
    pub no_notify: bool,
    /// Accept a missing identity and create a new one.
    pub reset_identity: bool,
    /// Device name (persisted by the core).
    pub name: Option<String>,
    /// Bind address (default: the wildcard).
    pub bind: Option<IpAddr>,
    /// Port for this run.
    pub port: Option<u16>,
    /// No mDNS.
    pub no_mdns: bool,
    /// Keep loopback addresses (several daemons on one host).
    pub loopback_dev: bool,
    /// Short dial timings (tests).
    pub dev_fast_dial: bool,
    /// No interface filter and no netlink monitor (loopback tests).
    pub no_iface_filter: bool,
    /// Backend restart timing.
    pub restart: RestartPolicy,
    /// How long to wait for the keyring to be unlocked ([`UNLOCK_WAIT`] if `None`).
    pub unlock_wait: Option<Duration>,
    /// Run the status-notifier tray (when built with the `tray` feature and the `Tray` setting
    /// is on). Off by default so tests never touch the real session bus; `nibbled` turns it on.
    pub enable_tray: bool,
    /// Where the current networks come from ("where to sync").
    pub networks: NetworkSource,
}

/// A start failure with its exit status.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{msg}")]
pub struct Fatal {
    /// Exit status.
    pub code: u8,
    /// Message for stderr or the journal.
    pub msg: String,
}

fn fatal(code: u8, msg: impl Into<String>) -> Fatal {
    Fatal {
        code,
        msg: msg.into(),
    }
}

fn core_config(o: &Options, data_dir: PathBuf) -> CoreConfig {
    use nibble_transport::TransportConfig;
    use nibble_transport::dial::DialTiming;
    let dial = if o.dev_fast_dial {
        DialTiming {
            hi_grace_ms: 300,
            hi_jitter_ms: 100,
            stagger_ms: 50,
            backoff_initial_ms: 100,
            backoff_max_ms: 1_000,
            ..DialTiming::default()
        }
    } else {
        DialTiming::default()
    };
    CoreConfig {
        data_dir: Some(data_dir),
        name: o.name.clone(),
        bind: o.bind.map_or(BindAddr::Wildcard, BindAddr::Specific),
        port: o.port,
        discovery: if o.no_mdns {
            DiscoveryMode::None
        } else {
            DiscoveryMode::default()
        },
        // The glue keeps images, passwords and copies while paused to itself, and does its own
        // echo check.
        watches_clipboard: false,
        loopback_dev: o.loopback_dev,
        transport: TransportConfig {
            dial,
            ..TransportConfig::default()
        },
        app_version: concat!("nibbled ", env!("CARGO_PKG_VERSION")).to_owned(),
        ..CoreConfig::default()
    }
}

/// A started daemon (for [`run`] and tests).
pub struct Running {
    /// The shared state.
    pub daemon: Arc<Daemon>,
    /// The bus connection (`None` with `no_dbus`).
    pub conn: Option<zbus::Connection>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running").finish_non_exhaustive()
    }
}

/// Start everything; returns once the core listens. `connector` replaces the system one
/// (tests).
pub async fn start(o: Options, connector: Option<Arc<dyn Connector>>) -> Result<Running, Fatal> {
    start_with(o, connector, None).await
}

/// [`start`] with a replacement for the bus's UID lookup of D-Bus callers (tests of the
/// same-user check).
pub async fn start_with(
    o: Options,
    connector: Option<Arc<dyn Connector>>,
    uid_lookup: Option<Arc<dyn dbus::UidLookup>>,
) -> Result<Running, Fatal> {
    let data_dir = o
        .data_dir
        .clone()
        .or_else(CoreConfig::default_data_dir)
        .ok_or_else(|| fatal(EXIT_FAILURE, "no home directory: pass --data-dir"))?;
    settings::ensure_private_dir(&data_dir)
        .map_err(|e| fatal(EXIT_FAILURE, format!("{}: {e}", data_dir.display())))?;
    let store = SettingsStore::new(&data_dir);
    let (stored, problem) = store.load();
    if let Some(p) = problem {
        tracing::warn!(problem = %p, "daemon settings");
    }
    let choice = Arc::new(RwLock::new(o.backend.unwrap_or(stored.backend)));

    // The bus first: fail early without a session bus.
    let conn = if o.no_dbus {
        None
    } else {
        let b = match &o.session_bus_address {
            Some(a) => zbus::connection::Builder::address(a.as_str()),
            None => zbus::connection::Builder::session(),
        };
        Some(b.build().await.map_err(|e| {
            fatal(
                EXIT_FAILURE,
                format!("cannot connect to the session bus: {e}"),
            )
        })?)
    };

    // A locked keyring that holds the identity: ask for it to be unlocked. In every other case
    // nothing here prompts.
    if crate::guard::read_marker(&data_dir).is_some_and(|m| m.store == "secret-service") {
        unlock_keyring(
            o.session_bus_address.as_deref(),
            o.unlock_wait.unwrap_or(UNLOCK_WAIT),
        )
        .await;
    }

    // Secrets (blocks up to ~5 s on a hung Secret Service).
    let (secrets, secret_backend) = {
        let dir = data_dir.clone();
        let bus = o.session_bus_address.clone();
        tokio::task::spawn_blocking(move || {
            nibble_platform_linux::open_secret_store_at(bus.as_deref(), &dir)
        })
        .await
        .map_err(|e| fatal(EXIT_FAILURE, e.to_string()))?
        .map_err(|e| fatal(EXIT_FAILURE, format!("secret store: {e}")))?
    };
    let notifier: Arc<dyn Notifier> = if o.no_notify {
        Arc::new(NoopNotifier)
    } else {
        Arc::new(DesktopNotifier::new())
    };
    if let Err(e) = crate::guard::check(&data_dir, &*secrets, &secret_backend, o.reset_identity) {
        if stored.notifications {
            notifier.notify(Notification::IdentityUnavailable);
            // Let the notification worker deliver it before the process exits.
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        return Err(fatal(EXIT_IDENTITY, e.0));
    }

    // Network monitor and the interface filter.
    let (signal_tx, signal_rx) = mpsc::unbounded_channel();
    let daemon_cell: Arc<OnceLock<Weak<Daemon>>> = Arc::new(OnceLock::new());
    let hooks = Arc::new(DaemonHooks::new(!o.no_iface_filter));
    let monitor = if o.no_iface_filter {
        None
    } else {
        let cell = daemon_cell.clone();
        let props = signal_tx.clone();
        match NetworkMonitor::start(move |ev| {
            if let Some(d) = cell.get().and_then(Weak::upgrade) {
                // The choice first, so that nothing is announced where it must not be.
                d.apply_where();
                d.core.on_network(ev);
            }
            // `ListeningAddresses` follows the interfaces.
            let _ = props.send(Signal::Properties);
        }) {
            Ok(m) => Some(Arc::new(m)),
            Err(e) => {
                tracing::warn!(error = %e, "no network monitor; network changes are noticed late");
                None
            }
        }
    };
    hooks.set_monitor(monitor.clone());

    let (core_tx, core_rx) = mpsc::unbounded_channel();
    let where_sync = WhereSync {
        source: o.networks.clone(),
        seen: Seen::default(),
        lock: Mutex::new(()),
    };
    let listen_policy = evaluate(&where_sync, &hooks, &stored).0;
    let core = Core::new(
        CoreConfig {
            listen_policy,
            max_image_bytes: max_image_bytes(&stored),
            ..core_config(&o, data_dir.clone())
        },
        secrets.clone() as Arc<dyn SecretStore>,
        Arc::new(Forward(core_tx)),
        hooks.clone(),
    )
    .map_err(|e| match e {
        CoreError::DataDirInUse => fatal(
            EXIT_IN_USE,
            format!(
                "{} is in use by another nibbled or nibble process",
                data_dir.display()
            ),
        ),
        e => fatal(EXIT_FAILURE, format!("cannot open the core: {e}")),
    })?;
    let core = Arc::new(core);
    hooks.set_extra_prefixes(core.settings().extra_local_prefixes);
    let id = core.identity().device_id;
    if let Err(e) = crate::guard::record(&data_dir, &id, &secret_backend) {
        tracing::warn!(error = %e, "could not write the identity marker");
    }
    tracing::info!(device = %id, secrets = crate::guard::store_name(&secret_backend),
        "identity loaded");

    let connector: Option<Arc<dyn Connector>> =
        match (connector, *choice.read().unwrap_or_else(|p| p.into_inner())) {
            (Some(c), _) => Some(c),
            (None, BackendChoice::None) => None,
            (None, _) => Some(Arc::new(SystemConnector::new(
                choice.clone(),
                secrets.clone() as Arc<dyn SecretStore>,
                notifier.clone(),
            ))),
        };

    // The glue is created now but connects only after the bus name is ours (a second
    // instance must not touch the clipboard).
    let (gate_tx, gate_rx) = oneshot::channel::<bool>();
    let gated: Option<Arc<dyn Connector>> = connector.map(|c| {
        Arc::new(Gated {
            inner: c,
            gate: tokio::sync::Mutex::new(Some(gate_rx)),
            open: std::sync::atomic::AtomicBool::new(false),
        }) as Arc<dyn Connector>
    });
    let (glue, glue_rx) = Glue::spawn_as(
        gated,
        core.clone() as Arc<dyn ClipSink>,
        notifier.clone(),
        glue_settings(&stored),
        o.restart,
        stored.stay_stopped && stored.sharing_stopped,
    );
    let (status, _) = watch::channel(CoreRun::Stopped);
    let daemon = Arc::new(Daemon {
        core: core.clone(),
        glue,
        hooks,
        monitor,
        settings: Mutex::new(stored),
        store,
        backend_choice: choice,
        secret_backend,
        status,
        pairing: Mutex::new(PairingCtl::default()),
        notifier,
        browsing: Mutex::default(),
        questions: Mutex::default(),
        waiting: Mutex::default(),
        taken: Mutex::default(),
        bus: conn.clone(),
        changes: watch::channel(()).0,
        where_sync,
    });
    let _ = daemon_cell.set(Arc::downgrade(&daemon));
    // The readmitted interfaces are known now.
    daemon.apply_where();

    let mut tasks = Vec::new();
    if let Some(c) = &conn {
        let lookup: Arc<dyn dbus::UidLookup> = match uid_lookup {
            Some(l) => l,
            None => Arc::new(
                BusUidLookup::new(c)
                    .await
                    .map_err(|e| fatal(EXIT_FAILURE, format!("D-Bus: {e}")))?,
            ),
        };
        let access = Arc::new(Access::new(Access::current_uid(), lookup));
        c.object_server()
            .at(dbus::OBJECT_PATH, DaemonIface::new(daemon.clone(), access))
            .await
            .map_err(|e| fatal(EXIT_FAILURE, format!("D-Bus: {e}")))?;
        let flags = zbus::fdo::RequestNameFlags::DO_NOT_QUEUE;
        match c.request_name_with_flags(dbus::BUS_NAME, flags).await {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner)
            | Ok(zbus::fdo::RequestNameReply::AlreadyOwner) => {}
            Ok(_) | Err(zbus::Error::NameTaken) => {
                let _ = gate_tx.send(false);
                daemon.glue.shutdown().await;
                return Err(fatal(
                    EXIT_NAME_TAKEN,
                    format!(
                        "another nibbled already owns {} on this session bus",
                        dbus::BUS_NAME
                    ),
                ));
            }
            Err(e) => {
                let _ = gate_tx.send(false);
                daemon.glue.shutdown().await;
                return Err(fatal(EXIT_FAILURE, format!("D-Bus name: {e}")));
            }
        }
        tasks.push(tokio::spawn(dbus::run_signals(c.clone(), signal_rx)));
    }
    let _ = gate_tx.send(true);
    #[cfg(feature = "tray")]
    if o.enable_tray {
        tasks.push(tokio::spawn(crate::tray::run(daemon.clone(), conn.clone())));
    }
    tasks.push(tokio::spawn(watch_sharing(daemon.clone())));
    tasks.push(tokio::spawn(watch_network(
        daemon.clone(),
        signal_tx.clone(),
    )));
    tasks.push(tokio::spawn(dispatch(
        daemon.clone(),
        core_rx,
        glue_rx,
        signal_tx,
    )));

    let mut run = daemon.core_run();
    daemon.status.send_replace(CoreRun::Starting);
    core.start();
    let started = tokio::time::timeout(START_TIMEOUT, async {
        loop {
            match &*run.borrow_and_update() {
                CoreRun::Running(a) => return Ok(Some(*a)),
                CoreRun::Silent => return Ok(None),
                CoreRun::Failed(e) => return Err(e.clone()),
                _ => {}
            }
            if run.changed().await.is_err() {
                return Err("the core stopped".to_owned());
            }
        }
    })
    .await;
    match started {
        Ok(Ok(None)) => tracing::info!("nibbled running; silent on this network"),
        Ok(Ok(Some(addr))) => tracing::info!(
            %addr,
            port = addr.port(),
            "nibbled running; listening on UDP and TCP port {} (open both in the firewall for \
             inbound connections)",
            addr.port()
        ),
        Ok(Err(e)) => return Err(fatal(EXIT_FAILURE, format!("the core did not start: {e}"))),
        Err(_) => return Err(fatal(EXIT_FAILURE, "the core did not start in time")),
    }
    Ok(Running {
        daemon,
        conn,
        tasks,
    })
}

/// Wait for the keyring, keeping systemd from giving up on the start. A failure is only logged:
/// the identity guard then refuses to start.
async fn unlock_keyring(bus: Option<&str>, wait: Duration) {
    let unlock = nibble_platform_linux::unlock_default_collection(bus, wait);
    tokio::pin!(unlock);
    let mut extend = tokio::time::interval(EXTEND_STEP);
    let result = loop {
        tokio::select! {
            biased;
            _ = extend.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::ExtendTimeoutUsec(EXTEND_BY_USEC)]);
            }
            r = &mut unlock => break r,
        }
    };
    if let Err(reason) = result {
        tracing::warn!(%reason, "keyring");
    }
}

/// Delays the first connect until the bus name is ours; never connects if it is not.
struct Gated {
    inner: Arc<dyn Connector>,
    gate: tokio::sync::Mutex<Option<oneshot::Receiver<bool>>>,
    open: std::sync::atomic::AtomicBool,
}

impl Connector for Gated {
    fn connect(
        &self,
    ) -> nibble_clipboard::BoxFuture<'_, Result<crate::glue::Connected, crate::glue::ConnectError>>
    {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            if let Some(g) = self.gate.lock().await.take() {
                self.open.store(g.await.unwrap_or(false), Ordering::Release);
            }
            if !self.open.load(Ordering::Acquire) {
                return Err(crate::glue::ConnectError {
                    backend: "none".into(),
                    reason: "the daemon is not starting".into(),
                    retry: false,
                    denied: false,
                });
            }
            self.inner.connect().await
        })
    }
}

impl Running {
    /// Stop: glue (backend), core, bus name.
    pub async fn shutdown(self) {
        let Running {
            daemon,
            conn,
            tasks,
        } = self;
        daemon.glue.shutdown().await;
        // What waits goes with the daemon, and so do the notifications with its text.
        let shown = std::mem::take(&mut *daemon.waiting.lock().unwrap_or_else(|p| p.into_inner()));
        if !shown.is_empty() {
            drop(shown);
            // The notification thread needs a moment to close them.
            tokio::time::sleep(NOTIFY_CLOSE).await;
        }
        let mut run = daemon.core_run();
        daemon.core.stop();
        let _ = tokio::time::timeout(STOP_TIMEOUT, async {
            loop {
                if matches!(
                    *run.borrow_and_update(),
                    CoreRun::Stopped | CoreRun::Failed(_)
                ) {
                    return;
                }
                if run.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        if let Some(c) = conn {
            let _ = c.release_name(dbus::BUS_NAME).await;
            let _ = c
                .object_server()
                .remove::<DaemonIface, _>(dbus::OBJECT_PATH)
                .await;
        }
        for t in tasks {
            t.abort();
        }
        tracing::info!("nibbled stopped");
    }
}

/// Run until SIGTERM or SIGINT. `READY=1` goes to systemd once the core listens.
pub async fn run(o: Options) -> Result<(), Fatal> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term =
        signal(SignalKind::terminate()).map_err(|e| fatal(EXIT_FAILURE, e.to_string()))?;
    let mut int =
        signal(SignalKind::interrupt()).map_err(|e| fatal(EXIT_FAILURE, e.to_string()))?;
    let running = tokio::select! {
        r = start(o, None) => r?,
        _ = term.recv() => return Ok(()),
        _ = int.recv() => return Ok(()),
    };
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    tokio::select! {
        _ = term.recv() => tracing::info!("SIGTERM"),
        _ = int.recv() => tracing::info!("SIGINT"),
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    running.shutdown().await;
    Ok(())
}

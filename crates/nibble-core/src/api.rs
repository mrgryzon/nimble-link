// SPDX-License-Identifier: GPL-3.0-or-later
//! Public value types of the core API. Plain data, cheap to clone, FFI-friendly
//! (`nibble-ffi` maps them to UniFFI records and enums). `Debug` never shows clipboard content,
//! content hashes or secrets.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use nibble_crypto::{DeviceId, IpPrefix, PublicKey};
pub use nibble_proto::v1::{ClipSource, DeviceKind, Sensitivity};
pub use nibble_sync::PeerPolicy as PeerGrants;
pub use nibble_sync::{
    DEFAULT_MAX_IMAGE_BYTES, ImageFormat, MAX_IMAGE_BYTES_CEILING, RecvMode, SendMode,
};
pub use nibble_transport::{BindAddr, PinFailure, SessionEnd, StatsSnapshot, TransportConfig, Via};

use nibble_crypto::PairingCode;
use nibble_discovery::PairingDevice;

use crate::files::FileAccess;
use crate::pairing::{InitiatorEvent, PairingPolicy, ResponderEvent, SecretUri};

/// Which discovery backend the core runs (06).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryMode {
    /// No discovery: only pairing, cached and manual addresses (tests, isolated setups).
    None,
    /// The `mdns-sd` backend (Linux desktop; feature `mdns`).
    #[cfg(feature = "mdns")]
    Mdns {
        /// Also use IPv6 (default off, ADR 0010 #32).
        ipv6: bool,
        /// Use only these interfaces (empty: all suitable ones).
        only_interfaces: Vec<String>,
    },
    /// The Avahi D-Bus backend (feature `avahi`), forced. With [`DiscoveryMode::Mdns`] the core
    /// already falls back to it when `mdns-sd` cannot bind UDP 5353.
    #[cfg(feature = "avahi")]
    Avahi {
        /// Also use IPv6 (default off, ADR 0010 #32).
        ipv6: bool,
        /// Use only these interfaces (empty: all suitable ones).
        only_interfaces: Vec<String>,
    },
    /// The platform runs mDNS ([`crate::PlatformHooks`] discovery hooks and
    /// [`crate::Core::on_discovery`]; Android `NsdManager`).
    External,
}

impl Default for DiscoveryMode {
    /// `Mdns` with the `mdns` feature, else `External`.
    fn default() -> Self {
        #[cfg(feature = "mdns")]
        return DiscoveryMode::Mdns {
            ipv6: false,
            only_interfaces: Vec::new(),
        };
        #[cfg(not(feature = "mdns"))]
        return DiscoveryMode::External;
    }
}

/// Whether the running core is on the network (docs/protocol/03 §3.4a, "where to sync"). The
/// platform sets it at start ([`CoreConfig::listen_policy`]) and at any time
/// ([`crate::Core::set_listen_policy`]).
///
/// A **silent** core announces nothing, has no UDP or TCP port open, dials nothing and has no
/// session; what is copied meanwhile is offered at the next connection, as when every peer is
/// offline. While a pairing is in progress (a window is open, or we dial a code) the core is
/// open whatever the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListenPolicy {
    /// Announce, listen and dial.
    #[default]
    Open,
    /// Silent, but browsing, until discovery recognises a paired device's announcement; then
    /// open until the network changes (the set of interfaces and prefixes, or
    /// [`NetworkEvent::Moved`]).
    OpenWhenSeen,
    /// Silent, and not browsing either.
    Silent,
}

/// How the core is set up. Settings the user changes at run time (name, kind, extra local
/// prefixes) are [`Settings`] and persisted; the fields here are per process.
#[derive(Debug, Clone)]
pub struct CoreConfig {
    /// Root of all state (peer store, address cache, settings and, with [`FileSecretStore`],
    /// secrets). `None`: the XDG data directory (`$XDG_DATA_HOME/nibble`). Several cores on one
    /// host need different directories. The directory must be dedicated: its mode is set to
    /// 0700.
    ///
    /// [`FileSecretStore`]: crate::FileSecretStore
    pub data_dir: Option<PathBuf>,
    /// If set, replaces the stored device name at start-up (and is persisted).
    pub name: Option<String>,
    /// If set, replaces the stored device kind at start-up (and is persisted). The CLI's
    /// `--kind phone` uses it.
    pub kind: Option<DeviceKind>,
    /// Bind address: the wildcard (PCs) or one specific address (Android Wi-Fi, tests).
    pub bind: BindAddr,
    /// Override the persisted per-install port for this run (`Some(0)`: ephemeral). `None`: the
    /// persisted port, chosen at random on first start (03 §3.1).
    pub port: Option<u16>,
    /// Discovery backend.
    pub discovery: DiscoveryMode,
    /// Where to sync, at start ([`crate::Core::set_listen_policy`] changes it).
    pub listen_policy: ListenPolicy,
    /// Transport tuning (timeouts, dial timing, limits). The core sets `local`, `bind`,
    /// `default_caps`, `extra_local_prefixes` and `bind_hook` itself.
    pub transport: TransportConfig,
    /// Pairing tuning ([`PairingPolicy::default`] is the spec).
    pub pairing: PairingPolicy,
    /// `Hello.app_version`.
    pub app_version: String,
    /// Development and tests on one host: loopback addresses from pairing and sessions are
    /// kept in the address cache as manual entries, so peers on 127.0.0.1 find each other again
    /// after a restart. Off in production (loopback is never cached otherwise, ADR 0010 #33).
    pub loopback_dev: bool,
    /// The lowest level passed to [`crate::CoreListener::on_log`].
    pub listener_log_level: LogLevel,
    /// Every change of the clipboard is submitted, our own writes included. `false` (Android, the
    /// daemon): received text is written even if it equals the current item (05 §5.5 check 10),
    /// and the caller itself leaves out its own writes (05 §5.7).
    pub watches_clipboard: bool,
    /// The largest image to send and receive; 0 (the default): no images, `clip.image` is not
    /// advertised. Changed at run time with [`crate::Core::set_max_image_bytes`].
    pub max_image_bytes: u64,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            name: None,
            kind: None,
            bind: BindAddr::Wildcard,
            port: None,
            discovery: DiscoveryMode::default(),
            listen_policy: ListenPolicy::Open,
            transport: TransportConfig::default(),
            pairing: PairingPolicy::default(),
            app_version: concat!("nibble ", env!("CARGO_PKG_VERSION")).to_owned(),
            loopback_dev: false,
            listener_log_level: LogLevel::Info,
            watches_clipboard: true,
            max_image_bytes: 0,
        }
    }
}

impl CoreConfig {
    /// The default data directory (`$XDG_DATA_HOME/nibble`, usually `~/.local/share/nibble`).
    pub fn default_data_dir() -> Option<PathBuf> {
        directories::ProjectDirs::from("io.github", "mrgryzon", "Nibble")
            .map(|d| d.data_dir().to_path_buf())
    }

    /// [`CoreConfig::data_dir`] or the default.
    pub fn resolved_data_dir(&self) -> Option<PathBuf> {
        self.data_dir.clone().or_else(Self::default_data_dir)
    }
}

/// User settings, persisted in the data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Display name sent in `Hello`, pairing and `DeviceInfoUpdate` (≤ 64 bytes; longer names
    /// are cut at a character boundary).
    pub name: String,
    /// Device kind (`PHONE`, `DESKTOP`, ...).
    pub kind: DeviceKind,
    /// `extra_local_prefixes` (ADR 0010 #8, 03 §3.1): extends local scope for inbound filtering
    /// and dialing (VPN/overlay networks). Default empty.
    pub extra_local_prefixes: Vec<IpPrefix>,
}

/// This device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// Device ID (01 §1.3).
    pub device_id: DeviceId,
    /// The identity public key.
    pub public_key: PublicKey,
    /// Fingerprint, full form (8 groups; comparisons use this, 01 §1.4).
    pub fingerprint: String,
    /// Fingerprint, short form (`ABCD-EFGH`).
    pub fingerprint_short: String,
    /// Display name.
    pub name: String,
    /// Device kind.
    pub kind: DeviceKind,
}

/// A peer's connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerState {
    /// A session is up.
    Connected,
    /// Paired as initiator, no session yet: the other device may not have stored us (02 §2.4,
    /// "waiting for the other device").
    Unconfirmed,
    /// No session.
    Offline,
}

/// A paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    /// Device ID.
    pub id: DeviceId,
    /// Display name: **untrusted** (from the peer), ≤ 64 bytes. Strip control and bidi
    /// characters before showing it (02 §2.4).
    pub name: String,
    /// Device kind as the peer reported it.
    pub kind: DeviceKind,
    /// Fingerprint, full form.
    pub fingerprint: String,
    /// Fingerprint, short form.
    pub fingerprint_short: String,
    /// Connection state.
    pub state: PeerState,
    /// Last session start or end (Unix seconds).
    pub last_seen_unix: Option<u64>,
    /// When it was paired (Unix seconds).
    pub paired_at_unix: u64,
    /// Local grants.
    pub grants: PeerGrants,
    /// What happens with files it sends.
    pub files: FileAccess,
    /// It may look through our shared folders ([`crate::Core::share_folder`]) and copy files from
    /// them. Off until the user turns it on.
    pub browse: bool,
    /// Whether we may look through its shared folders, by the capabilities of the session it has
    /// now. `None`: not connected, or it does not know browsing (an older one).
    pub may_browse: Option<bool>,
}

/// A partial change of a peer's [`PeerGrants`]: `None` keeps the value
/// ([`crate::Core::change_peer_grants`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerGrantsChange {
    /// [`PeerGrants::send`].
    pub send: Option<SendMode>,
    /// [`PeerGrants::recv`].
    pub recv: Option<RecvMode>,
    /// [`PeerGrants::send_sensitive`].
    pub send_sensitive: Option<bool>,
    /// [`PeerGrants::recv_sensitive`].
    pub recv_sensitive: Option<bool>,
    /// [`PeerInfo::files`]. `Off` also stops what is on its way.
    pub files: Option<FileAccess>,
    /// [`PeerInfo::browse`]. Off also ends what it is reading.
    pub browse: Option<bool>,
}

impl PeerGrantsChange {
    pub(crate) fn apply(&self, g: &mut PeerGrants) {
        g.send = self.send.unwrap_or(g.send);
        g.recv = self.recv.unwrap_or(g.recv);
        g.send_sensitive = self.send_sensitive.unwrap_or(g.send_sensitive);
        g.recv_sensitive = self.recv_sensitive.unwrap_or(g.recv_sensitive);
    }
}

/// Why a peer was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalReason {
    /// The user removed it here ([`crate::Core::unpair`]).
    Local,
    /// The peer removed this device (`Unpair` or close `UNPAIRED`, 02 §2.5): "P removed this
    /// device".
    ByPeer,
}

/// A clipboard item ID (05 §5.1): `origin.counter`. Not secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId {
    /// The device that copied it.
    pub origin: DeviceId,
    /// Per-origin counter.
    pub counter: u64,
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.origin, self.counter)
    }
}

impl ItemId {
    pub(crate) fn to_sync(self) -> nibble_sync::ClipItemId {
        nibble_sync::ClipItemId {
            origin: crate::runtime::sync_id(&self.origin),
            counter: self.counter,
        }
    }
}

impl From<nibble_sync::ClipItemId> for ItemId {
    fn from(id: nibble_sync::ClipItemId) -> Self {
        Self {
            origin: crate::runtime::crypto_id(id.origin),
            counter: id.counter,
        }
    }
}

/// What a clipboard item holds. `Debug` shows the size only, never the content.
#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    /// UTF-8 text.
    Text(String),
    /// An image, handed on as it is: nothing here decodes or converts it.
    Image {
        /// Its format.
        format: ImageFormat,
        /// The bytes, shared.
        data: Arc<[u8]>,
    },
}

impl Content {
    /// The canonical MIME type.
    pub fn mime(&self) -> &'static str {
        match self {
            Content::Text(_) => nibble_sync::policy::TEXT_MIME,
            Content::Image { format, .. } => format.mime(),
        }
    }

    /// The bytes.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Content::Text(t) => t.as_bytes(),
            Content::Image { data, .. } => data,
        }
    }

    /// The text, if it is text.
    pub fn text(&self) -> Option<&str> {
        match self {
            Content::Text(t) => Some(t),
            Content::Image { .. } => None,
        }
    }
}

impl fmt::Debug for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Content::Text(_) => "Text",
            Content::Image { .. } => "Image",
        };
        write!(f, "{kind}(<{} bytes>)", self.bytes().len())
    }
}

/// A local clipboard change from the platform (05 §5.7): clipboard watcher, tile, share,
/// `PROCESS_TEXT`, app-open, logcat. The core applies the policy again (defence in depth).
#[derive(Clone, PartialEq, Eq)]
pub struct LocalClip {
    /// What was copied.
    pub content: Content,
    /// Sensitivity hint of the source platform (05 §5.8).
    pub sensitivity: Sensitivity,
    /// How it was captured.
    pub source: ClipSource,
    /// The change is our own write (source identity or the `application/x-nibble-origin`
    /// marker, 05 §5.9).
    pub own_write: bool,
    /// The platform marked it excluded from remote clipboards (Android ≥ 37.2): never synced.
    pub excluded_from_remote: bool,
}

impl LocalClip {
    /// A normal, automatically captured text change.
    pub fn text(text: impl Into<String>) -> Self {
        Self::of(Content::Text(text.into()))
    }

    /// A normal, automatically captured image change.
    pub fn image(format: ImageFormat, data: impl Into<Arc<[u8]>>) -> Self {
        Self::of(Content::Image {
            format,
            data: data.into(),
        })
    }

    fn of(content: Content) -> Self {
        Self {
            content,
            sensitivity: Sensitivity::Normal,
            source: ClipSource::Auto,
            own_write: false,
            excluded_from_remote: false,
        }
    }
}

impl fmt::Debug for LocalClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalClip")
            .field("content", &self.content)
            .field("sensitivity", &self.sensitivity)
            .field("source", &self.source)
            .field("own_write", &self.own_write)
            .field("excluded_from_remote", &self.excluded_from_remote)
            .finish()
    }
}

/// The immediate answer to [`crate::Core::submit_local_clip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitResult {
    /// Passed the checks that need no engine state; queued for the sync engine. The final
    /// outcome (new item, or skipped as an echo) arrives as a
    /// [`DiagnosticEvent::Sync`] `LocalItemCreated` / `LocalSkipped` event.
    Queued,
    /// Not synced.
    Skipped(SkipReason),
}

/// Why a local change is not synced (05 §5.7, §5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The core is not running.
    NotRunning,
    /// Empty text.
    Empty,
    /// Our own write.
    OwnWrite,
    /// Excluded from remote clipboards by the platform.
    Excluded,
    /// Contains `nibble://pair`.
    PairingUri,
    /// Sensitive and no peer has `send_sensitive`.
    Sensitive,
    /// An image, and images are not synced here.
    ImagesOff,
    /// The bytes do not start like the image format they are said to be.
    NotAnImage,
    /// Larger than the local send limit (text 1 MiB, images
    /// [`CoreConfig::max_image_bytes`]): tell the user.
    TooLarge {
        /// Size in bytes.
        size: u64,
    },
}

/// A received item to write to the clipboard. `Debug` shows only its size.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteClip {
    /// Its ID (on Linux, offer `application/x-nibble-origin` = [`RemoteClip::origin_marker`]).
    pub id: ItemId,
    /// The device it came from (always the origin: sync is direct only).
    pub from: DeviceId,
    /// What to write.
    pub content: Content,
    /// Set the platform's sensitive flag (05 §5.9) and keep it out of any history.
    pub sensitive: bool,
    /// The core will ask to clear it after this many seconds ([`CoreListener::on_clear_clip`]);
    /// 0: never.
    ///
    /// [`CoreListener::on_clear_clip`]: crate::CoreListener::on_clear_clip
    pub ttl_seconds: u32,
}

impl RemoteClip {
    /// The text, if the item is text.
    pub fn text(&self) -> Option<&str> {
        self.content.text()
    }

    /// The `application/x-nibble-origin` marker content of 05 §5.9: `<origin base32>.<counter>`.
    pub fn origin_marker(&self) -> String {
        self.id.to_string()
    }
}

impl fmt::Debug for RemoteClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteClip")
            .field("id", &self.id)
            .field("from", &self.from)
            .field("content", &self.content)
            .field("sensitive", &self.sensitive)
            .field("ttl_seconds", &self.ttl_seconds)
            .finish()
    }
}

/// A received item that waits until the user takes or discards it ([`RecvMode::Ask`]). Cheap to
/// clone. `Debug` shows only its size.
#[derive(Clone, PartialEq, Eq)]
pub struct WaitingClip {
    /// Its ID, for [`crate::Core::take_clip`] and [`crate::Core::discard_clip`].
    pub id: ItemId,
    /// The device it came from.
    pub from: DeviceId,
    /// When it arrived (Unix seconds).
    pub arrived_unix: u64,
    /// A password or similar: never show its content. It goes away by itself (05 §5.8).
    pub sensitive: bool,
    image: Option<ImageFormat>,
    data: nibble_sync::ClipData,
}

impl WaitingClip {
    /// The text, if the item is text.
    pub fn text(&self) -> Option<&str> {
        match self.image {
            None => std::str::from_utf8(self.data.as_bytes()).ok(),
            Some(_) => None,
        }
    }

    /// The format, if the item is an image.
    pub fn image_format(&self) -> Option<ImageFormat> {
        self.image
    }

    /// The bytes of the image file, if the item is an image.
    pub fn image(&self) -> Option<&[u8]> {
        self.image.map(|_| self.data.as_bytes())
    }

    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.data.len() as u64
    }
}

impl From<&nibble_sync::HeldItem> for WaitingClip {
    fn from(h: &nibble_sync::HeldItem) -> Self {
        let id = ItemId::from(h.id);
        Self {
            id,
            from: id.origin,
            arrived_unix: h.arrived_ms / 1000,
            sensitive: h.sensitive,
            image: h.image,
            data: h.data.clone(),
        }
    }
}

impl fmt::Debug for WaitingClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitingClip")
            .field("id", &self.id)
            .field("arrived_unix", &self.arrived_unix)
            .field("sensitive", &self.sensitive)
            .field("image", &self.image)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

/// Clear the clipboard if it still holds item `id` (05 §5.8). Holds the content hash privately;
/// `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct ClearClip {
    /// The item whose TTL elapsed.
    pub id: ItemId,
    pub(crate) hash: nibble_sync::ContentHash,
}

impl ClearClip {
    /// A clear request for item `id` whose content is `text`. The core makes these itself when
    /// a TTL elapses; this constructor is for tests of platform glue and needs no secret.
    pub fn for_text(id: ItemId, text: &str) -> Self {
        Self::of(id, nibble_sync::policy::TEXT_MIME, text.as_bytes())
    }

    /// [`ClearClip::for_text`] for any content.
    pub fn for_content(id: ItemId, content: &Content) -> Self {
        Self::of(id, content.mime(), content.bytes())
    }

    fn of(id: ItemId, mime: &str, data: &[u8]) -> Self {
        let h = nibble_crypto::content_hash(mime, data)
            .map(|h| *h.as_bytes())
            .unwrap_or([0; 32]);
        Self {
            id,
            hash: nibble_sync::ContentHash(h),
        }
    }

    /// True if `text` is this item's content (compare with what the clipboard holds now).
    pub fn matches(&self, text: &str) -> bool {
        self.matches_bytes(nibble_sync::policy::TEXT_MIME, text.as_bytes())
    }

    /// [`ClearClip::matches`] for any content.
    pub fn matches_content(&self, content: &Content) -> bool {
        self.matches_bytes(content.mime(), content.bytes())
    }

    fn matches_bytes(&self, mime: &str, data: &[u8]) -> bool {
        nibble_crypto::content_hash(mime, data).is_ok_and(|h| h.as_bytes() == &self.hash.0)
    }
}

impl fmt::Debug for ClearClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClearClip")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Identifies one [`crate::Core::pair_from_uri`] or [`crate::Core::pair_from_code`] attempt in [`PairingUpdate::Initiator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PairingHandle(pub u64);

/// Pairing progress for the UI.
#[derive(Debug, Clone)]
pub enum PairingUpdate {
    /// A window is open (we are R): show `uri` as QR code and link. The URI is a **secret**:
    /// never log it; mark it sensitive if copied (02 §2.1).
    WindowOpened {
        /// The pairing URI.
        uri: SecretUri,
        /// Until the secret expires.
        expires_in: Duration,
    },
    /// A window with an 8-digit code is open (we are R): show it. It is a **secret**, like the
    /// URI. Sent again with `renewed` when a wrong attempt used it up.
    Code {
        /// The code.
        code: PairingCode,
        /// Our addresses, most likely first, for a user who has to type one on the other device.
        addrs: Vec<SocketAddr>,
        /// Until it expires.
        expires_in: Duration,
        /// It replaces the one shown before, in the same window.
        renewed: bool,
    },
    /// Opening a window failed (no usable address, lockout).
    WindowFailed {
        /// Why (no secrets).
        error: String,
        /// The lockout after too many wrong codes: when a code can be shown again.
        retry_in: Option<Duration>,
    },
    /// A device that shows a code was found on the network, or changed (06 §6.7), while
    /// [`crate::Core::set_pairing_browsing`] is on. **Untrusted**: anyone can announce any name.
    DeviceFound(PairingDevice),
    /// It is gone.
    DeviceLost {
        /// The entry.
        instance: nibble_crypto::DiscTag,
    },
    /// Responder progress and results, including `Paired` (with both short fingerprints) and
    /// `WindowClosed`.
    Responder(ResponderEvent),
    /// Initiator progress and the result (`Finished`): `Ok` with
    /// [`crate::pairing::PairedInfo::peer_confirmed`] false means "check the other screen"
    /// (ADR 0010 #7).
    Initiator {
        /// The attempt.
        handle: PairingHandle,
        /// The event.
        event: InitiatorEvent,
    },
}

/// The core's run state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreStatus {
    /// Listening.
    Started {
        /// The bound address (with the real port).
        local_addr: SocketAddr,
        /// The per-install port was used (false: it was busy, an ephemeral one is used).
        per_install_port: bool,
    },
    /// Starting failed; the core is stopped.
    StartFailed {
        /// Why.
        error: String,
    },
    /// Started, but silent ([`ListenPolicy`]): nothing is bound. `Started` follows when it
    /// opens; it may alternate with this one.
    Silent,
    /// Stopped (after [`crate::Core::stop`]).
    Stopped,
}

/// Log levels for [`crate::CoreListener::on_log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// Debugging detail.
    Debug,
    /// Normal operation.
    Info,
    /// Something unexpected.
    Warn,
    /// A failure.
    Error,
}

/// Diagnostic events (07 §7.6: IDs, sizes, codes, addresses only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticEvent {
    /// A sync-engine event (local item created or skipped, offer decided, ack, peer clock
    /// ahead, not offered). Device IDs inside are `nibble_sync::DeviceId` (same bytes).
    Sync(nibble_sync::Event),
    /// A session came up.
    SessionUp {
        /// The peer.
        peer: DeviceId,
        /// Its address.
        remote: SocketAddr,
        /// We dialed.
        we_dialed: bool,
    },
    /// A session ended.
    SessionDown {
        /// The peer.
        peer: DeviceId,
        /// Why.
        reason: SessionEnd,
    },
    /// A TLS pin check failed. Trust is never changed by this (02 §2.6).
    PinFailure {
        /// The peer, if known.
        peer: Option<DeviceId>,
        /// The remote address.
        remote: SocketAddr,
        /// What failed.
        kind: PinFailure,
    },
    /// Stored state was invalid and (partly) dropped, or could not be written.
    Storage {
        /// What happened (file and reason; no content).
        problem: String,
    },
    /// Unpair did not stick (SR2-06): `peer` is removed and its pin is gone, but writing the
    /// removal to the peer store failed, also on a retry, so the peer would come back after a
    /// restart. The core keeps retrying on later saves and when it stops; reported once per
    /// peer until a write succeeds.
    UnpairNotPersisted {
        /// The removed peer.
        peer: DeviceId,
        /// Why the write failed (file and reason; no content).
        problem: String,
    },
}

/// A discovery observation from the platform ([`DiscoveryMode::External`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformDiscoveryEvent {
    /// A `_nibble._udp` instance was resolved.
    Resolved {
        /// The instance name.
        instance: String,
        /// Its addresses (filtered to local scope by the core).
        addrs: Vec<SocketAddr>,
    },
    /// An instance disappeared.
    Lost {
        /// The instance name.
        instance: String,
    },
    /// The platform's registration of our instance failed: the core asks again.
    RegistrationFailed,
    /// A `_nibble-pair._udp` instance was resolved.
    PairingResolved {
        /// The instance name.
        instance: String,
        /// Its TXT strings (key, value).
        txt: Vec<(String, Vec<u8>)>,
        /// Its addresses (filtered to local scope by the core).
        addrs: Vec<SocketAddr>,
    },
    /// A `_nibble-pair._udp` instance disappeared.
    PairingLost {
        /// The instance name.
        instance: String,
    },
}

/// A network change reported by the platform (`NetworkMonitor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkEvent {
    /// Interfaces or addresses changed (or a network became available): re-read on-link
    /// prefixes, reset reconnect backoff, re-announce.
    Changed,
    /// As [`NetworkEvent::Changed`], and the platform knows that this is another network (by
    /// its name or gateway), even if addresses and prefixes are the same: with
    /// [`ListenPolicy::OpenWhenSeen`] the core is silent again.
    Moved,
    /// Rebind the endpoint to this specific address (Android: the Wi-Fi address changed,
    /// 03 §3.1), keeping the port where possible. On a stopped core it sets the address that
    /// the next start binds.
    Rebind {
        /// The new local address.
        addr: std::net::IpAddr,
    },
}

/// One live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDiag {
    /// The peer.
    pub peer: DeviceId,
    /// Its address.
    pub remote: SocketAddr,
    /// Over UDP, or TCP where UDP is blocked (03 §3.9).
    pub via: Via,
    /// We dialed it.
    pub we_dialed: bool,
    /// Since (Unix seconds).
    pub since_unix: u64,
}

/// Per-peer counters (sizes and counts only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PeerCounters {
    /// `ClipOffer`s we sent to this peer (always our own items).
    pub offers_sent: u64,
    /// `ClipOffer`s received from this peer.
    pub offers_received: u64,
    /// Offers from this peer whose origin was a third device (rejected, 05 §5.5 check 3).
    pub foreign_offers: u64,
    /// Items from this peer written to the clipboard.
    pub applied: u64,
    /// Pulls served to this peer.
    pub pulls_served: u64,
    /// Pulls started from this peer.
    pub pulls_started: u64,
    /// Sessions that came up.
    pub sessions: u64,
    /// Times this peer looked into our shared folders: lists and files, also refused ones.
    pub browse_requests: u64,
    /// When it last did (Unix seconds).
    pub last_browse_unix: Option<u64>,
}

/// A diagnostics snapshot. Never contains content.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diagnostics {
    /// The core is running.
    pub running: bool,
    /// The bound address.
    pub local_addr: Option<SocketAddr>,
    /// The per-install port is in use.
    pub per_install_port: bool,
    /// Peers can also connect over TCP, on the same port (false: another program has it).
    pub tcp_listening: bool,
    /// Live sessions.
    pub sessions: Vec<SessionDiag>,
    /// Transport counters.
    pub transport: StatsSnapshot,
    /// Per-peer counters (peers with any activity this run).
    pub peers: Vec<(DeviceId, PeerCounters)>,
    /// Local items created this run.
    pub local_items: u64,
    /// TLS pin failures this run.
    pub pin_failures: u64,
    /// The last few warnings and errors (no content).
    pub last_errors: Vec<String>,
    /// The discovery backend in use: `"mdns-sd"`, `"avahi"`, `"external"` or `"none"` (also when
    /// the core is not running).
    pub discovery_backend: String,
}

/// Errors of the core API.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// No data directory (no `$HOME`) or it cannot be created or used.
    #[error("data directory: {0}")]
    DataDir(String),
    /// Another core uses this data directory.
    #[error("the data directory is in use by another instance")]
    DataDirInUse,
    /// The secret store failed (e.g. the identity file has a wide mode).
    #[error(transparent)]
    Secrets(#[from] crate::platform::SecretError),
    /// The stored identity is invalid.
    #[error("the stored identity is invalid")]
    Identity,
    /// The tokio runtime could not be created.
    #[error("runtime: {0}")]
    Runtime(String),
    /// Not a valid pairing link (kind of error only; the link itself is never echoed).
    #[error("not a valid pairing link ({0})")]
    InvalidLink(&'static str),
    /// Not a pairing code.
    #[error("not a pairing code (expected 8 digits)")]
    InvalidCode,
    /// The link is this device's own.
    #[error("this is this device's own pairing link")]
    OwnLink,
    /// A pairing attempt is already running.
    #[error("a pairing attempt is already running")]
    PairingBusy,
    /// The core is not running (call `start()` first).
    #[error("the core is not running")]
    NotRunning,
    /// No such peer.
    #[error("no such peer")]
    UnknownPeer,
    /// The item does not wait (any more): taken, discarded, replaced by a newer one or expired.
    #[error("the item is not there any more")]
    UnknownClip,
    /// Not a valid address (`host:port`).
    #[error("not a valid address (expected host:port)")]
    InvalidAddress,
    /// This platform cannot store files.
    #[error("files are not supported here")]
    FilesUnsupported,
    /// No file, or more than 128.
    #[error("1 to 128 files can be sent at once")]
    FileCount,
    /// The folder for received files cannot be used.
    #[error("the folder cannot be used: {0}")]
    FileFolder(crate::files::FileError),
    /// An invalid setting.
    #[error("invalid setting: {0}")]
    InvalidSetting(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_clip_for_text_matches_only_that_text() {
        let id = ItemId {
            origin: DeviceId::from_bytes(&[1; 16]).unwrap(),
            counter: 7,
        };
        let c = ClearClip::for_text(id, "secret");
        assert!(c.matches("secret"));
        assert!(!c.matches("secret "));
        assert!(!c.matches(""));
        assert!(!format!("{c:?}").contains("secret"));
    }
}

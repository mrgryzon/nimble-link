// SPDX-License-Identifier: GPL-3.0-or-later
//! Records and enums, and their mapping from and to the core's types. Device IDs cross as
//! strings (the core's machine form), addresses as strings, durations as seconds.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;

use nibble_core as core;

use crate::FileAccess;

use crate::FfiError;

pub(crate) fn parse_id(s: &str) -> Result<core::DeviceId, FfiError> {
    core::DeviceId::parse(s).map_err(|_| FfiError::InvalidDeviceId)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceKind {
    Unspecified,
    Phone,
    Tablet,
    Desktop,
    Laptop,
}

impl From<core::DeviceKind> for DeviceKind {
    fn from(k: core::DeviceKind) -> Self {
        match k {
            core::DeviceKind::Unspecified => Self::Unspecified,
            core::DeviceKind::Phone => Self::Phone,
            core::DeviceKind::Tablet => Self::Tablet,
            core::DeviceKind::Desktop => Self::Desktop,
            core::DeviceKind::Laptop => Self::Laptop,
        }
    }
}

impl From<DeviceKind> for core::DeviceKind {
    fn from(k: DeviceKind) -> Self {
        match k {
            DeviceKind::Unspecified => Self::Unspecified,
            DeviceKind::Phone => Self::Phone,
            DeviceKind::Tablet => Self::Tablet,
            DeviceKind::Desktop => Self::Desktop,
            DeviceKind::Laptop => Self::Laptop,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl From<core::LogLevel> for LogLevel {
    fn from(l: core::LogLevel) -> Self {
        match l {
            core::LogLevel::Debug => Self::Debug,
            core::LogLevel::Info => Self::Info,
            core::LogLevel::Warn => Self::Warn,
            core::LogLevel::Error => Self::Error,
        }
    }
}

impl From<LogLevel> for core::LogLevel {
    fn from(l: LogLevel) -> Self {
        match l {
            LogLevel::Debug => Self::Debug,
            LogLevel::Info => Self::Info,
            LogLevel::Warn => Self::Warn,
            LogLevel::Error => Self::Error,
        }
    }
}

/// How the core is set up. Discovery is always driven by the app
/// ([`crate::PlatformHooks`] and `on_discovery`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NibbleConfig {
    /// A directory for this app's state only (its mode is set to 0700).
    pub data_dir: String,
    /// Replaces the stored device name at start-up.
    #[uniffi(default = None)]
    pub name: Option<String>,
    /// Phone or tablet: the app knows which device it runs on.
    pub kind: DeviceKind,
    /// One local IP address to bind to; `None` binds all.
    #[uniffi(default = None)]
    pub bind_address: Option<String>,
    /// Development and tests on one host: keep loopback addresses.
    #[uniffi(default = false)]
    pub loopback_dev: bool,
    /// The lowest level passed to `CoreListener::on_log`.
    pub log_level: LogLevel,
    /// Where to sync, at start; `None`: `Open` (every network).
    #[uniffi(default = None)]
    pub listen_policy: Option<ListenPolicy>,
}

impl NibbleConfig {
    pub(crate) fn into_core(self) -> Result<core::CoreConfig, FfiError> {
        if self.data_dir.is_empty() {
            return Err(FfiError::DataDir {
                detail: "empty path".into(),
            });
        }
        let bind = match self.bind_address {
            None => core::BindAddr::Wildcard,
            Some(a) => core::BindAddr::Specific(a.parse().map_err(|_| FfiError::InvalidAddress)?),
        };
        let mut config = core::CoreConfig {
            data_dir: Some(self.data_dir.into()),
            name: self.name,
            kind: Some(self.kind.into()),
            bind,
            discovery: core::DiscoveryMode::External,
            loopback_dev: self.loopback_dev,
            listener_log_level: self.log_level.into(),
            // Android shows the clipboard only to the app in focus.
            watches_clipboard: false,
            max_image_bytes: core::DEFAULT_MAX_IMAGE_BYTES,
            listen_policy: self.listen_policy.map(Into::into).unwrap_or_default(),
            ..core::CoreConfig::default()
        };
        // A phone has less to spend on unauthenticated connections (07 §7.3).
        config.transport.preauth = core::PreAuthLimits::android();
        Ok(config)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub fingerprint: String,
    pub fingerprint_short: String,
    pub name: String,
    pub kind: DeviceKind,
}

impl From<core::DeviceIdentity> for DeviceIdentity {
    fn from(i: core::DeviceIdentity) -> Self {
        Self {
            device_id: i.device_id.to_string(),
            fingerprint: i.fingerprint,
            fingerprint_short: i.fingerprint_short,
            name: i.name,
            kind: i.kind.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Settings {
    pub name: String,
    pub kind: DeviceKind,
    /// CIDR notation, e.g. a VPN's network.
    pub extra_local_prefixes: Vec<String>,
}

impl From<core::Settings> for Settings {
    fn from(s: core::Settings) -> Self {
        Self {
            name: s.name,
            kind: s.kind.into(),
            extra_local_prefixes: s
                .extra_local_prefixes
                .iter()
                .map(|p| p.to_string())
                .collect(),
        }
    }
}

impl TryFrom<Settings> for core::Settings {
    type Error = FfiError;

    fn try_from(s: Settings) -> Result<Self, FfiError> {
        let extra_local_prefixes = s
            .extra_local_prefixes
            .iter()
            .map(|p| p.parse())
            .collect::<Result<_, _>>()
            .map_err(|_| FfiError::InvalidSetting {
                detail: "not a network prefix".into(),
            })?;
        Ok(Self {
            name: s.name,
            kind: s.kind.into(),
            extra_local_prefixes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PeerState {
    Connected,
    /// Paired, but no session yet: the other device may not have stored us.
    Unconfirmed,
    Offline,
}

impl From<core::PeerState> for PeerState {
    fn from(s: core::PeerState) -> Self {
        match s {
            core::PeerState::Connected => Self::Connected,
            core::PeerState::Unconfirmed => Self::Unconfirmed,
            core::PeerState::Offline => Self::Offline,
        }
    }
}

/// What of this device's clipboard goes to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SendMode {
    /// Every copy.
    Auto,
    /// Only what the user sends: a clip with [`ClipSource::Manual`].
    Manual,
    Never,
}

impl From<core::SendMode> for SendMode {
    fn from(m: core::SendMode) -> Self {
        match m {
            core::SendMode::Auto => Self::Auto,
            core::SendMode::Manual => Self::Manual,
            core::SendMode::Never => Self::Never,
        }
    }
}

impl From<SendMode> for core::SendMode {
    fn from(m: SendMode) -> Self {
        match m {
            SendMode::Auto => Self::Auto,
            SendMode::Manual => Self::Manual,
            SendMode::Never => Self::Never,
        }
    }
}

/// What happens with what a peer sends to the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ReceiveMode {
    /// It is written at once.
    Auto,
    /// It waits until the user takes it ([`WaitingClip`]).
    Ask,
    Never,
}

impl From<core::RecvMode> for ReceiveMode {
    fn from(m: core::RecvMode) -> Self {
        match m {
            core::RecvMode::Auto => Self::Auto,
            core::RecvMode::Ask => Self::Ask,
            core::RecvMode::Never => Self::Never,
        }
    }
}

impl From<ReceiveMode> for core::RecvMode {
    fn from(m: ReceiveMode) -> Self {
        match m {
            ReceiveMode::Auto => Self::Auto,
            ReceiveMode::Ask => Self::Ask,
            ReceiveMode::Never => Self::Never,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct PeerGrants {
    pub send: SendMode,
    pub receive: ReceiveMode,
    pub send_sensitive: bool,
    pub receive_sensitive: bool,
}

impl From<core::PeerGrants> for PeerGrants {
    fn from(g: core::PeerGrants) -> Self {
        Self {
            send: g.send.into(),
            receive: g.recv.into(),
            send_sensitive: g.send_sensitive,
            receive_sensitive: g.recv_sensitive,
        }
    }
}

impl From<PeerGrants> for core::PeerGrants {
    fn from(g: PeerGrants) -> Self {
        Self {
            send: g.send.into(),
            recv: g.receive.into(),
            send_sensitive: g.send_sensitive,
            recv_sensitive: g.receive_sensitive,
        }
    }
}

/// A partial change of [`PeerGrants`]: `None` keeps the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct PeerGrantsChange {
    #[uniffi(default = None)]
    pub send: Option<SendMode>,
    #[uniffi(default = None)]
    pub receive: Option<ReceiveMode>,
    #[uniffi(default = None)]
    pub send_sensitive: Option<bool>,
    #[uniffi(default = None)]
    pub receive_sensitive: Option<bool>,
    #[uniffi(default = None)]
    pub files: Option<FileAccess>,
    /// May look through our shared folders; off also ends what it is reading.
    #[uniffi(default = None)]
    pub browse: Option<bool>,
}

impl From<PeerGrantsChange> for core::PeerGrantsChange {
    fn from(c: PeerGrantsChange) -> Self {
        Self {
            send: c.send.map(Into::into),
            recv: c.receive.map(Into::into),
            send_sensitive: c.send_sensitive,
            recv_sensitive: c.receive_sensitive,
            files: c.files.map(Into::into),
            browse: c.browse,
        }
    }
}

/// A paired device.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PeerInfo {
    pub id: String,
    /// **Untrusted** (from the peer): strip control and bidi characters before showing it.
    pub name: String,
    pub kind: DeviceKind,
    pub fingerprint: String,
    pub fingerprint_short: String,
    pub state: PeerState,
    pub last_seen_unix: Option<u64>,
    pub paired_at_unix: u64,
    pub grants: PeerGrants,
    /// What happens with files it sends.
    pub files: FileAccess,
    /// It may look through our shared folders.
    pub browse: bool,
    /// Whether we may look through its. `None`: not connected, or it does not know browsing.
    pub may_browse: Option<bool>,
}

impl From<core::PeerInfo> for PeerInfo {
    fn from(p: core::PeerInfo) -> Self {
        Self {
            id: p.id.to_string(),
            name: p.name,
            kind: p.kind.into(),
            fingerprint: p.fingerprint,
            fingerprint_short: p.fingerprint_short,
            state: p.state.into(),
            last_seen_unix: p.last_seen_unix,
            paired_at_unix: p.paired_at_unix,
            grants: p.grants.into(),
            files: p.files.into(),
            browse: p.browse,
            may_browse: p.may_browse,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RemovalReason {
    Local,
    ByPeer,
}

impl From<core::RemovalReason> for RemovalReason {
    fn from(r: core::RemovalReason) -> Self {
        match r {
            core::RemovalReason::Local => Self::Local,
            core::RemovalReason::ByPeer => Self::ByPeer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ItemId {
    pub origin: String,
    pub counter: u64,
}

impl From<core::ItemId> for ItemId {
    fn from(i: core::ItemId) -> Self {
        Self {
            origin: i.origin.to_string(),
            counter: i.counter,
        }
    }
}

impl TryFrom<ItemId> for core::ItemId {
    type Error = FfiError;

    fn try_from(i: ItemId) -> Result<Self, FfiError> {
        Ok(Self {
            origin: parse_id(&i.origin)?,
            counter: i.counter,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Sensitivity {
    Normal,
    Sensitive,
    UserMarked,
}

impl From<Sensitivity> for core::Sensitivity {
    fn from(s: Sensitivity) -> Self {
        match s {
            Sensitivity::Normal => Self::Normal,
            Sensitivity::Sensitive => Self::Sensitive,
            Sensitivity::UserMarked => Self::UserMarked,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ClipSource {
    Unspecified,
    Auto,
    Manual,
}

impl From<ClipSource> for core::ClipSource {
    fn from(s: ClipSource) -> Self {
        match s {
            ClipSource::Unspecified => Self::Unspecified,
            ClipSource::Auto => Self::Auto,
            ClipSource::Manual => Self::Manual,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl From<ImageFormat> for core::ImageFormat {
    fn from(f: ImageFormat) -> Self {
        match f {
            ImageFormat::Png => Self::Png,
            ImageFormat::Jpeg => Self::Jpeg,
            ImageFormat::Webp => Self::Webp,
            ImageFormat::Gif => Self::Gif,
        }
    }
}

impl From<core::ImageFormat> for ImageFormat {
    fn from(f: core::ImageFormat) -> Self {
        match f {
            core::ImageFormat::Png => Self::Png,
            core::ImageFormat::Jpeg => Self::Jpeg,
            core::ImageFormat::Webp => Self::Webp,
            core::ImageFormat::Gif => Self::Gif,
        }
    }
}

/// What a clipboard item holds. `toString()` shows only its size.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
#[uniffi::export(Debug)]
pub enum Content {
    Text {
        text: String,
    },
    /// The bytes of the image file, as they are.
    Image {
        format: ImageFormat,
        data: Vec<u8>,
    },
}

impl fmt::Debug for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text } => write!(f, "Text(<{} bytes>)", text.len()),
            Self::Image { format, data } => {
                write!(f, "Image({format:?}, <{} bytes>)", data.len())
            }
        }
    }
}

impl From<Content> for core::Content {
    fn from(c: Content) -> Self {
        match c {
            Content::Text { text } => Self::Text(text),
            Content::Image { format, data } => Self::Image {
                format: format.into(),
                data: data.into(),
            },
        }
    }
}

impl From<core::Content> for Content {
    fn from(c: core::Content) -> Self {
        match c {
            core::Content::Text(text) => Self::Text { text },
            core::Content::Image { format, data } => Self::Image {
                format: format.into(),
                data: data.to_vec(),
            },
        }
    }
}

/// A local clipboard change. `toString()` shows only its size.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct LocalClip {
    pub content: Content,
    pub sensitivity: Sensitivity,
    pub source: ClipSource,
    /// Our own write to the clipboard.
    pub own_write: bool,
    /// The platform excluded it from remote clipboards.
    pub excluded_from_remote: bool,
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

impl From<LocalClip> for core::LocalClip {
    fn from(c: LocalClip) -> Self {
        Self {
            content: c.content.into(),
            sensitivity: c.sensitivity.into(),
            source: c.source.into(),
            own_write: c.own_write,
            excluded_from_remote: c.excluded_from_remote,
        }
    }
}

/// A received item to write to the clipboard. `toString()` shows only its size.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct RemoteClip {
    pub id: ItemId,
    pub from: String,
    pub content: Content,
    /// Set the platform's sensitive flag and keep it out of any history.
    pub sensitive: bool,
    /// The core asks to clear it after this many seconds; 0: never.
    pub ttl_seconds: u32,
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

impl From<core::RemoteClip> for RemoteClip {
    fn from(c: core::RemoteClip) -> Self {
        Self {
            id: c.id.into(),
            from: c.from.to_string(),
            content: c.content.into(),
            sensitive: c.sensitive,
            ttl_seconds: c.ttl_seconds,
        }
    }
}

/// A received item that waits until the user takes or discards it. `toString()` shows only its
/// size.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
#[uniffi::export(Debug)]
pub struct WaitingClip {
    pub id: ItemId,
    /// The device it came from.
    pub from: String,
    pub arrived_unix: u64,
    /// A password or similar; [`Self::text`] is left out then. It goes away by itself.
    pub sensitive: bool,
    /// The whole text. `None`: an image, or sensitive.
    pub text: Option<String>,
    /// `None`: text. The bytes come from `waiting_image`.
    pub image: Option<ImageFormat>,
    /// In bytes, also of what is left out.
    pub size: u64,
}

impl fmt::Debug for WaitingClip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitingClip")
            .field("id", &self.id)
            .field("arrived_unix", &self.arrived_unix)
            .field("sensitive", &self.sensitive)
            .field("image", &self.image)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl From<&core::WaitingClip> for WaitingClip {
    fn from(w: &core::WaitingClip) -> Self {
        Self {
            id: w.id.into(),
            from: w.from.to_string(),
            arrived_unix: w.arrived_unix,
            sensitive: w.sensitive,
            text: w.text().filter(|_| !w.sensitive).map(str::to_owned),
            image: w.image_format().map(Into::into),
            size: w.size(),
        }
    }
}

/// Clear the clipboard if it still holds this item. The content hash stays in Rust.
#[derive(Debug, uniffi::Object)]
pub struct ClearClip(pub(crate) core::ClearClip);

#[uniffi::export]
impl ClearClip {
    pub fn id(&self) -> ItemId {
        self.0.id.into()
    }

    /// True if this is the item's content.
    pub fn matches(&self, content: Content) -> bool {
        self.0.matches_content(&content.into())
    }
}

/// Why a local change is not synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SkipReason {
    NotRunning,
    Empty,
    OwnWrite,
    Excluded,
    PairingUri,
    Sensitive,
    /// Tell the user.
    TooLarge {
        size: u64,
    },
    NotText,
    /// Images are not synced here.
    ImagesOff,
    /// The bytes do not start like the image format they are said to be.
    NotAnImage,
    /// Same content as the last applied or written item.
    Echo,
    CounterExhausted,
}

impl From<core::SkipReason> for SkipReason {
    fn from(r: core::SkipReason) -> Self {
        match r {
            core::SkipReason::NotRunning => Self::NotRunning,
            core::SkipReason::Empty => Self::Empty,
            core::SkipReason::OwnWrite => Self::OwnWrite,
            core::SkipReason::Excluded => Self::Excluded,
            core::SkipReason::PairingUri => Self::PairingUri,
            core::SkipReason::Sensitive => Self::Sensitive,
            core::SkipReason::ImagesOff => Self::ImagesOff,
            core::SkipReason::NotAnImage => Self::NotAnImage,
            core::SkipReason::TooLarge { size } => Self::TooLarge { size },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SubmitResult {
    /// The outcome follows as a diagnostic event.
    Queued,
    Skipped {
        reason: SkipReason,
    },
}

impl From<core::SubmitResult> for SubmitResult {
    fn from(r: core::SubmitResult) -> Self {
        match r {
            core::SubmitResult::Queued => Self::Queued,
            core::SubmitResult::Skipped(reason) => Self::Skipped {
                reason: reason.into(),
            },
        }
    }
}

/// What the app's `NsdManager` saw. Addresses are `ip:port` or `[ipv6]:port`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum DiscoveryEvent {
    Resolved {
        instance: String,
        addrs: Vec<String>,
    },
    Lost {
        instance: String,
    },
    RegistrationFailed,
    /// A `_nibble-pair._udp` instance, with its TXT strings.
    PairingResolved {
        instance: String,
        txt: HashMap<String, Vec<u8>>,
        addrs: Vec<String>,
    },
    PairingLost {
        instance: String,
    },
}

/// One unusable address must not hide the others.
fn usable(addrs: &[String]) -> Vec<SocketAddr> {
    addrs
        .iter()
        .filter_map(|a| a.parse::<SocketAddr>().ok())
        .collect()
}

impl From<DiscoveryEvent> for core::PlatformDiscoveryEvent {
    fn from(e: DiscoveryEvent) -> Self {
        match e {
            DiscoveryEvent::Resolved { instance, addrs } => Self::Resolved {
                instance,
                addrs: usable(&addrs),
            },
            DiscoveryEvent::Lost { instance } => Self::Lost { instance },
            DiscoveryEvent::RegistrationFailed => Self::RegistrationFailed,
            DiscoveryEvent::PairingResolved {
                instance,
                txt,
                addrs,
            } => Self::PairingResolved {
                instance,
                txt: txt.into_iter().collect(),
                addrs: usable(&addrs),
            },
            DiscoveryEvent::PairingLost { instance } => Self::PairingLost { instance },
        }
    }
}

/// Where to sync (docs/protocol/03 §3.4a). A pairing in progress opens the node anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ListenPolicy {
    /// Announce, listen and dial.
    Open,
    /// Only browse, until a paired device's announcement; then open until the network changes.
    OpenWhenSeen,
    /// Nothing at all.
    Silent,
}

impl From<ListenPolicy> for core::ListenPolicy {
    fn from(p: ListenPolicy) -> Self {
        match p {
            ListenPolicy::Open => Self::Open,
            ListenPolicy::OpenWhenSeen => Self::OpenWhenSeen,
            ListenPolicy::Silent => Self::Silent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkEvent {
    Changed,
    /// As `Changed`, and this is another network (another Wi-Fi name or gateway), even if
    /// the addresses look the same: `OpenWhenSeen` is silent again.
    Moved,
    /// The Wi-Fi address changed. On a stopped node: the address the next start binds.
    Rebind {
        addr: String,
    },
}

impl TryFrom<NetworkEvent> for core::NetworkEvent {
    type Error = FfiError;

    fn try_from(e: NetworkEvent) -> Result<Self, FfiError> {
        Ok(match e {
            NetworkEvent::Changed => Self::Changed,
            NetworkEvent::Moved => Self::Moved,
            NetworkEvent::Rebind { addr } => Self::Rebind {
                addr: addr.parse().map_err(|_| FfiError::InvalidAddress)?,
            },
        })
    }
}

/// The instance to register with `NsdManager`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AdvertisedInstance {
    pub instance: String,
    pub port: u16,
}

impl From<core::AdvertisedInstance> for AdvertisedInstance {
    fn from(a: core::AdvertisedInstance) -> Self {
        Self {
            instance: a.instance.to_string(),
            port: a.port,
        }
    }
}

/// What to register on `_nibble-pair._udp` while a code is shown (06 §6.7).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingAdvertisement {
    pub instance: String,
    pub port: u16,
    /// The TXT strings, to register as they are.
    pub txt: HashMap<String, Vec<u8>>,
}

impl From<core::PairingAdvertisement> for PairingAdvertisement {
    fn from(a: core::PairingAdvertisement) -> Self {
        // `v` is `PairRequest.v` of codes; the core's own list of these is not public.
        let txt = [("v", "2".to_owned()), ("n", a.name), ("k", a.kind)];
        Self {
            instance: a.instance.to_string(),
            port: a.port,
            txt: txt
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.into_bytes()))
                .collect(),
        }
    }
}

/// A device that shows a code. **Untrusted**: anyone on the network can announce anything.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingDevice {
    /// Identifies the entry while it is shown.
    pub instance: String,
    /// May be empty. Plain text only.
    pub name: String,
    pub kind: DeviceKind,
    /// Where to dial.
    pub addresses: Vec<String>,
}

impl From<core::PairingDevice> for PairingDevice {
    fn from(d: core::PairingDevice) -> Self {
        Self {
            instance: d.instance.to_string(),
            name: d.name,
            kind: match d.kind.as_str() {
                "phone" => DeviceKind::Phone,
                "tablet" => DeviceKind::Tablet,
                "desktop" => DeviceKind::Desktop,
                "laptop" => DeviceKind::Laptop,
                _ => DeviceKind::Unspecified,
            },
            addresses: d.addrs.iter().map(ToString::to_string).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LocalInterface {
    pub name: String,
    pub ip: String,
    pub prefix_len: u8,
}

/// What a session runs over (docs/protocol/03 §3.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Via {
    Udp,
    /// The backup where UDP is blocked.
    Tcp,
}

impl From<core::Via> for Via {
    fn from(v: core::Via) -> Self {
        match v {
            core::Via::Udp => Self::Udp,
            core::Via::Tcp => Self::Tcp,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionDiag {
    pub peer: String,
    pub remote: String,
    pub via: Via,
    pub we_dialed: bool,
    pub since_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PeerCounters {
    pub peer: String,
    pub offers_sent: u64,
    pub offers_received: u64,
    pub foreign_offers: u64,
    pub applied: u64,
    pub pulls_served: u64,
    pub pulls_started: u64,
    pub sessions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TransportStats {
    pub dropped_datagrams: u64,
    pub dropped_attempts: u64,
    pub retries: u64,
    pub inbound_inflight: u64,
    pub handshake_timeouts: u64,
    pub unauthorized: u64,
    pub pairing_refused: u64,
}

/// A snapshot for the diagnostics screen. Never content.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Diagnostics {
    pub running: bool,
    pub local_address: Option<String>,
    pub per_install_port: bool,
    /// Peers can also connect over TCP, on the same port (false: another program has it).
    pub tcp_listening: bool,
    pub sessions: Vec<SessionDiag>,
    pub transport: TransportStats,
    pub peers: Vec<PeerCounters>,
    pub local_items: u64,
    pub pin_failures: u64,
    pub last_errors: Vec<String>,
    pub discovery_backend: String,
}

impl From<core::Diagnostics> for Diagnostics {
    fn from(d: core::Diagnostics) -> Self {
        let t = d.transport;
        Self {
            running: d.running,
            local_address: d.local_addr.map(|a| a.to_string()),
            per_install_port: d.per_install_port,
            tcp_listening: d.tcp_listening,
            sessions: d
                .sessions
                .into_iter()
                .map(|s| SessionDiag {
                    peer: s.peer.to_string(),
                    remote: s.remote.to_string(),
                    via: s.via.into(),
                    we_dialed: s.we_dialed,
                    since_unix: s.since_unix,
                })
                .collect(),
            transport: TransportStats {
                dropped_datagrams: t.dropped_datagrams,
                dropped_attempts: t.dropped_attempts,
                retries: t.retries,
                inbound_inflight: t.inbound_inflight as u64,
                handshake_timeouts: t.handshake_timeouts,
                unauthorized: t.unauthorized,
                pairing_refused: t.pairing_refused,
            },
            peers: d
                .peers
                .into_iter()
                .map(|(peer, c)| PeerCounters {
                    peer: peer.to_string(),
                    offers_sent: c.offers_sent,
                    offers_received: c.offers_received,
                    foreign_offers: c.foreign_offers,
                    applied: c.applied,
                    pulls_served: c.pulls_served,
                    pulls_started: c.pulls_started,
                    sessions: c.sessions,
                })
                .collect(),
            local_items: d.local_items,
            pin_failures: d.pin_failures,
            last_errors: d.last_errors,
            discovery_backend: d.discovery_backend,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> NibbleConfig {
        NibbleConfig {
            data_dir: "/x".into(),
            name: None,
            kind: DeviceKind::Tablet,
            bind_address: None,
            loopback_dev: false,
            log_level: LogLevel::Warn,
            listen_policy: None,
        }
    }

    #[test]
    fn config_maps_to_the_core() {
        let c = config().into_core().unwrap();
        assert_eq!(c.kind, Some(core::DeviceKind::Tablet));
        assert_eq!(c.bind, core::BindAddr::Wildcard);
        assert_eq!(c.discovery, core::DiscoveryMode::External);
        assert_eq!(c.listener_log_level, core::LogLevel::Warn);
        assert_eq!(c.listen_policy, core::ListenPolicy::Open);
        assert_eq!(c.transport.preauth, core::PreAuthLimits::android());
        let mut quiet = config();
        quiet.listen_policy = Some(ListenPolicy::Silent);
        assert_eq!(
            quiet.into_core().unwrap().listen_policy,
            core::ListenPolicy::Silent
        );
        let mut bad = config();
        bad.bind_address = Some("example.org".into());
        assert_eq!(bad.into_core().unwrap_err(), FfiError::InvalidAddress);
        let mut bad = config();
        bad.data_dir.clear();
        assert!(matches!(bad.into_core(), Err(FfiError::DataDir { .. })));
    }

    #[test]
    fn images_map_both_ways() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Webp,
            ImageFormat::Gif,
        ] {
            let ours = Content::Image {
                format,
                data: vec![1, 2, 3],
            };
            let theirs = core::Content::from(ours.clone());
            assert_eq!(theirs.bytes(), [1, 2, 3]);
            assert_eq!(Content::from(theirs), ours);
        }
        assert_eq!(config().into_core().unwrap().max_image_bytes, 20 << 20);
    }

    #[test]
    fn clips_never_show_their_content() {
        let local = LocalClip {
            content: Content::Text {
                text: "hunter2".into(),
            },
            sensitivity: Sensitivity::Sensitive,
            source: ClipSource::Manual,
            own_write: false,
            excluded_from_remote: false,
        };
        let remote = RemoteClip {
            id: ItemId {
                origin: "a".into(),
                counter: 1,
            },
            from: "a".into(),
            content: Content::Image {
                format: ImageFormat::Png,
                data: b"hunter2".to_vec(),
            },
            sensitive: true,
            ttl_seconds: 45,
        };
        for s in [format!("{local:?}"), format!("{remote:?}")] {
            assert!(s.contains("<7 bytes>") && !s.contains("hunter2"), "{s}");
            assert!(!s.contains("104, 117"), "{s}");
        }
    }

    #[test]
    fn device_ids_are_parsed_strictly() {
        let id = core::DeviceId::from_bytes(&[7; 16]).unwrap();
        assert_eq!(parse_id(&id.to_string()), Ok(id));
        for bad in ["", "abc", "not a device id", &"a".repeat(1000)] {
            assert_eq!(parse_id(bad), Err(FfiError::InvalidDeviceId));
        }
    }

    #[test]
    fn unusable_discovery_addresses_are_skipped() {
        let e = DiscoveryEvent::Resolved {
            instance: "i".into(),
            addrs: vec![
                "junk".into(),
                "192.0.2.1:5".into(),
                "[2001:db8::1]:6".into(),
            ],
        };
        let core::PlatformDiscoveryEvent::Resolved { addrs, .. } = e.into() else {
            panic!("wrong variant");
        };
        assert_eq!(addrs.len(), 2);
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed access to nibbled on the session bus (docs/desktop/dbus-api.md). All reading of the
//! daemon's dictionaries happens here: a missing or wrongly typed key never panics.

use std::collections::HashMap;

use gtk::gio::prelude::*;
use gtk::{gio, glib};

/// The daemon's well-known bus name.
pub const BUS_NAME: &str = "io.github.mrgryzon.Nibble.Daemon1";
/// Its object path.
pub const OBJECT_PATH: &str = "/io/github/mrgryzon/Nibble/Daemon1";
/// Its interface.
pub const INTERFACE: &str = BUS_NAME;
const ERROR_PREFIX: &str = "io.github.mrgryzon.Nibble.Error.";

/// What kind of device a peer is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    Phone,
    Tablet,
    Desktop,
    Laptop,
    #[default]
    Unknown,
}

impl Kind {
    fn from_word(word: Option<&str>) -> Self {
        match word {
            Some("phone") => Self::Phone,
            Some("tablet") => Self::Tablet,
            Some("desktop") => Self::Desktop,
            Some("laptop") => Self::Laptop,
            _ => Self::Unknown,
        }
    }
}

/// The connection to a peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PeerState {
    Connected,
    /// Paired here, not yet confirmed by the other device.
    Unconfirmed,
    #[default]
    Offline,
}

/// Which of our copies a peer gets (`Send`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SendMode {
    Auto,
    /// Only what is sent on purpose.
    Manual,
    /// Also what a newer or older daemon says that we do not know.
    #[default]
    Never,
}

impl SendMode {
    /// In the order of the choice on a device's page.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Manual, Self::Never];

    fn word(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Never => "never",
        }
    }
}

/// What happens with copies of a peer (`Receive`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RecvMode {
    Auto,
    /// They wait until the user takes them.
    Ask,
    #[default]
    Never,
}

impl RecvMode {
    /// In the order of the choice on a device's page.
    pub const ALL: [Self; 3] = [Self::Auto, Self::Ask, Self::Never];

    fn word(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }
}

/// The two password switches of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    SendSensitive,
    ReceiveSensitive,
}

impl Grant {
    pub const ALL: [Self; 2] = [Self::SendSensitive, Self::ReceiveSensitive];

    fn key(self) -> &'static str {
        match self {
            Self::SendSensitive => "SendSensitive",
            Self::ReceiveSensitive => "ReceiveSensitive",
        }
    }
}

/// What happens with files a peer sends (`Files`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAccess {
    Save,
    Ask,
    Off,
}

impl FileAccess {
    pub const ALL: [Self; 3] = [Self::Save, Self::Ask, Self::Off];

    fn word(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Ask => "ask",
            Self::Off => "off",
        }
    }
}

/// The grants of a peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grants {
    pub send: SendMode,
    pub receive: RecvMode,
    pub send_sensitive: bool,
    pub receive_sensitive: bool,
}

impl Grants {
    pub fn get(self, grant: Grant) -> bool {
        match grant {
            Grant::SendSensitive => self.send_sensitive,
            Grant::ReceiveSensitive => self.receive_sensitive,
        }
    }

    #[must_use]
    pub fn with(mut self, grant: Grant, on: bool) -> Self {
        match grant {
            Grant::SendSensitive => self.send_sensitive = on,
            Grant::ReceiveSensitive => self.receive_sensitive = on,
        }
        self
    }
}

/// A paired device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    /// Device ID.
    pub id: String,
    /// The name the peer gave itself: **untrusted**, show it through [`crate::text`] only.
    pub name: String,
    pub kind: Kind,
    pub state: PeerState,
    pub fingerprint: String,
    /// Last session start or end, Unix seconds (0: never).
    pub last_seen: u64,
    /// Unix seconds (0: unknown).
    pub paired_at: u64,
    pub grants: Grants,
    /// `None`: the daemon cannot send files.
    pub files: Option<FileAccess>,
    /// It may look through our shared folders. `None`: the daemon cannot share folders.
    pub browse: Option<bool>,
    /// We may look through its shared folders. `None`: not connected, or it (or the daemon) is an
    /// older one that does not know browsing.
    pub may_browse: Option<bool>,
}

impl Peer {
    /// From an `a{sv}` peer dictionary; `None` without a usable `Id`.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        if v.type_() != glib::VariantTy::VARDICT {
            return None;
        }
        let dict = glib::VariantDict::new(Some(v));
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        let seconds = |key: &str| dict.lookup::<u64>(key).ok().flatten().unwrap_or(0);
        let send = string("Send").unwrap_or_default();
        let receive = string("Receive").unwrap_or_default();
        let modes = Grants {
            send: SendMode::ALL
                .into_iter()
                .find(|m| m.word() == send)
                .unwrap_or_default(),
            receive: RecvMode::ALL
                .into_iter()
                .find(|m| m.word() == receive)
                .unwrap_or_default(),
            ..Grants::default()
        };
        let grants = Grant::ALL.into_iter().fold(modes, |g, grant| {
            let on = dict.lookup::<bool>(grant.key()).ok().flatten();
            g.with(grant, on.unwrap_or(false))
        });
        Some(Self {
            fingerprint: string("Fingerprint").unwrap_or_default(),
            last_seen: seconds("LastSeen"),
            paired_at: seconds("PairedAt"),
            grants,
            files: string("Files")
                .and_then(|word| FileAccess::ALL.into_iter().find(|a| a.word() == word)),
            browse: dict.lookup::<bool>("Browse").ok().flatten(),
            may_browse: dict.lookup::<bool>("MayBrowse").ok().flatten(),
            id: string("Id").filter(|id| !id.is_empty())?,
            name: string("Name").unwrap_or_default(),
            kind: Kind::from_word(string("Kind").as_deref()),
            state: match string("State").as_deref() {
                Some("connected") => PeerState::Connected,
                Some("unconfirmed") => PeerState::Unconfirmed,
                _ => PeerState::Offline,
            },
        })
    }
}

/// The peers in the reply of `Peers` (`(aa{sv})`).
pub fn peers_from_reply(reply: &glib::Variant) -> Vec<Peer> {
    if reply.type_().as_str() != "(aa{sv})" {
        return Vec::new();
    }
    reply
        .child_value(0)
        .iter()
        .filter_map(|v| Peer::from_variant(&v))
        .collect()
}

/// What the settings page shows of `GetSettings` (`Paused` is the "Sync" switch).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub name: String,
    pub sync_sensitive: bool,
    pub text_cap_bytes: u32,
    pub sync_images: bool,
    pub backend: String,
    pub notifications: bool,
    /// A notification of a waiting copy shows the start of its text.
    pub notification_text: bool,
    pub tray: bool,
    pub stay_stopped: bool,
    /// Where to sync: `every`, `found` or `chosen`.
    pub sync_on: String,
    /// Where received files go. `None`: the daemon cannot receive files.
    pub file_folder: Option<String>,
}

impl Settings {
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        let boolean = |key: &str| dict.lookup::<bool>(key).ok().flatten().unwrap_or(false);
        Some(Self {
            name: string("Name").unwrap_or_default(),
            sync_sensitive: boolean("SyncSensitive"),
            text_cap_bytes: dict
                .lookup::<u32>("TextCapBytes")
                .ok()
                .flatten()
                .unwrap_or(0),
            sync_images: boolean("SyncImages"),
            backend: string("Backend").unwrap_or_default(),
            notifications: boolean("Notifications"),
            notification_text: boolean("NotificationText"),
            tray: boolean("Tray"),
            stay_stopped: boolean("StayStopped"),
            sync_on: string("SyncOn").unwrap_or_default(),
            file_folder: string("FileFolder"),
        })
    }
}

/// One change of the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Name(String),
    SyncSensitive(bool),
    TextCap(u32),
    SyncImages(bool),
    Backend(String),
    Notifications(bool),
    NotificationText(bool),
    Tray(bool),
    StayStopped(bool),
    SyncOn(String),
    /// Empty: the default folder.
    FileFolder(String),
}

impl Change {
    fn entry(&self) -> (&'static str, glib::Variant) {
        match self {
            Self::Name(v) => ("Name", v.to_variant()),
            Self::SyncSensitive(v) => ("SyncSensitive", v.to_variant()),
            Self::TextCap(v) => ("TextCapBytes", v.to_variant()),
            Self::SyncImages(v) => ("SyncImages", v.to_variant()),
            Self::Backend(v) => ("Backend", v.to_variant()),
            Self::Notifications(v) => ("Notifications", v.to_variant()),
            Self::NotificationText(v) => ("NotificationText", v.to_variant()),
            Self::Tray(v) => ("Tray", v.to_variant()),
            Self::StayStopped(v) => ("StayStopped", v.to_variant()),
            Self::SyncOn(v) => ("SyncOn", v.to_variant()),
            Self::FileFolder(v) => ("FileFolder", v.to_variant()),
        }
    }

    pub fn apply(&self, s: &mut Settings) {
        match self.clone() {
            Self::Name(v) => s.name = v,
            Self::SyncSensitive(v) => s.sync_sensitive = v,
            Self::TextCap(v) => s.text_cap_bytes = v,
            Self::SyncImages(v) => s.sync_images = v,
            Self::Backend(v) => s.backend = v,
            Self::Notifications(v) => s.notifications = v,
            Self::NotificationText(v) => s.notification_text = v,
            Self::Tray(v) => s.tray = v,
            Self::StayStopped(v) => s.stay_stopped = v,
            Self::SyncOn(v) => s.sync_on = v,
            // Only the daemon knows which folder is the default.
            Self::FileFolder(v) if v.is_empty() => {}
            Self::FileFolder(v) => s.file_folder = Some(v),
        }
    }
}

/// A network of `Networks`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Network {
    pub id: String,
    /// Private, and **untrusted**: show it through [`crate::text`] only.
    pub name: String,
    /// In the list of chosen networks.
    pub chosen: bool,
    /// This computer is on it now.
    pub current: bool,
}

impl std::fmt::Debug for Network {
    /// Without the name and the id, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Network")
            .field("chosen", &self.chosen)
            .field("current", &self.current)
            .finish_non_exhaustive()
    }
}

/// The networks in the reply of `Networks` (`(aa{sv})`); those without an `Id` are left out.
pub fn networks_from_reply(reply: &glib::Variant) -> Vec<Network> {
    if reply.type_().as_str() != "(aa{sv})" {
        return Vec::new();
    }
    reply
        .child_value(0)
        .iter()
        .filter_map(|v| {
            let dict = dictionary(&v)?;
            let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
            let boolean = |key: &str| dict.lookup::<bool>(key).ok().flatten().unwrap_or(false);
            Some(Network {
                id: string("Id").filter(|id| !id.is_empty())?,
                name: string("Name").unwrap_or_default(),
                chosen: boolean("Chosen"),
                current: boolean("Current"),
            })
        })
        .collect()
}

/// What the diagnostics page shows of `Diagnostics`. Its texts are the daemon's: show them
/// through [`crate::text`] only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diagnostics {
    pub version: String,
    pub paused: bool,
    pub listening_port: u16,
    pub listening_addresses: Vec<String>,
    /// (device ID, remote address, "UDP" or "TCP") of each live session.
    pub sessions: Vec<(String, String, String)>,
    pub backend: String,
    pub backend_state: String,
    pub backend_error: String,
    /// X11 inside a Wayland session.
    pub backend_degraded: bool,
    pub secret_store: String,
    pub secret_store_reason: String,
    pub last_errors: Vec<String>,
    /// Why nothing is listening: empty, `waiting-for-device` or `network-not-chosen`.
    pub silent: String,
}

impl Diagnostics {
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| {
            dict.lookup::<String>(key)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let boolean = |key: &str| dict.lookup::<bool>(key).ok().flatten().unwrap_or(false);
        let strings = |key: &str| {
            dict.lookup::<Vec<String>>(key)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let session = |v: glib::Variant| {
            let dict = dictionary(&v)?;
            let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
            Some((
                string("Peer")?,
                string("Remote")?,
                string("Via").unwrap_or_default(),
            ))
        };
        let sessions = dict
            .lookup_value("Sessions", None)
            .filter(|v| v.type_().as_str() == "aa{sv}")
            .map(|v| v.iter().filter_map(session).collect())
            .unwrap_or_default();
        Some(Self {
            version: string("Version"),
            paused: boolean("Paused"),
            listening_port: dict
                .lookup::<u16>("ListeningPort")
                .ok()
                .flatten()
                .unwrap_or(0),
            listening_addresses: strings("ListeningAddresses"),
            sessions,
            backend: string("Backend"),
            backend_state: string("BackendState"),
            backend_error: string("BackendError"),
            backend_degraded: boolean("BackendDegraded"),
            secret_store: string("SecretStore"),
            secret_store_reason: string("SecretStoreReason"),
            last_errors: strings("LastErrors"),
            silent: string("Silent"),
        })
    }
}

fn dictionary(v: &glib::Variant) -> Option<glib::VariantDict> {
    (v.type_() == glib::VariantTy::VARDICT).then(|| glib::VariantDict::new(Some(v)))
}

/// A device that shows a pairing code (`PairingDeviceFound`). Anyone on the network can
/// announce anything: **untrusted**.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundDevice {
    /// The daemon's name for this entry.
    pub id: String,
    /// Show it through [`crate::text`] only.
    pub name: String,
    pub kind: Kind,
    /// Where to dial, all of this one entry.
    pub addresses: Vec<String>,
}

impl FoundDevice {
    /// From the `a{sv}` of the signal; `None` without an `Id` or an address.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        Some(Self {
            id: string("Id").filter(|id| !id.is_empty())?,
            name: string("Name").unwrap_or_default(),
            kind: Kind::from_word(string("Kind").as_deref()),
            addresses: dict
                .lookup::<Vec<String>>("Addresses")
                .ok()
                .flatten()
                .filter(|a| !a.is_empty())?,
        })
    }
}

/// Why a call failed. It never carries the D-Bus message: that must not be shown or logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    AccessDenied,
    NotRunning,
    /// "Sync" is off.
    Paused,
    InvalidLink,
    OwnLink,
    PairingBusy,
    /// Too many wrong codes: no code can be shown for a while.
    PairingLocked,
    InvalidCode,
    UnknownPeer,
    InvalidAddress,
    InvalidArgument,
    InvalidSetting,
    Timeout,
    ClipboardUnavailable,
    /// No waiting copy with that ID (any more).
    UnknownClip,
    Refused,
    Failed,
    /// No answer from the daemon (gone, or the bus failed).
    Unreachable,
}

impl Error {
    /// From the D-Bus error name (`None`: not an error reply of the other side).
    pub fn from_name(name: Option<&str>) -> Self {
        let Some(name) = name else {
            return Self::Unreachable;
        };
        match name.strip_prefix(ERROR_PREFIX) {
            Some("AccessDenied") => Self::AccessDenied,
            Some("NotRunning") => Self::NotRunning,
            Some("Paused") => Self::Paused,
            Some("InvalidLink") => Self::InvalidLink,
            Some("OwnLink") => Self::OwnLink,
            Some("PairingBusy") => Self::PairingBusy,
            Some("PairingLocked") => Self::PairingLocked,
            Some("InvalidCode") => Self::InvalidCode,
            Some("UnknownPeer") => Self::UnknownPeer,
            Some("InvalidAddress") => Self::InvalidAddress,
            Some("InvalidArgument") => Self::InvalidArgument,
            Some("InvalidSetting") => Self::InvalidSetting,
            Some("Timeout") => Self::Timeout,
            Some("ClipboardUnavailable") => Self::ClipboardUnavailable,
            Some("UnknownClip") => Self::UnknownClip,
            Some("Refused") => Self::Refused,
            _ => match name.strip_prefix("org.freedesktop.DBus.Error.") {
                Some("ServiceUnknown" | "NameHasNoOwner" | "NoReply") => Self::Unreachable,
                _ => Self::Failed,
            },
        }
    }
}

impl From<glib::Error> for Error {
    fn from(e: glib::Error) -> Self {
        Self::from_name(gio::DBusError::remote_error(&e).as_deref())
    }
}

/// A pairing link or code. It is a secret (02 §2.1): `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(link: String) -> Self {
        Self(link)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// A `PairingUpdate`: progress of a window (ours or another program's) or of an attempt
/// with a link or code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Update {
    /// `Role` = `initiator` (else `responder`).
    pub initiator: bool,
    pub event: String,
    pub handle: Option<u64>,
    pub reason: Option<String>,
    pub peer_id: Option<String>,
    /// Untrusted.
    pub peer_name: Option<String>,
    pub peer_fingerprint: Option<String>,
    pub own_fingerprint: Option<String>,
    pub peer_confirmed: Option<bool>,
    pub success: Option<bool>,
    pub fresh_code: bool,
    /// What a new window shows: `link` or `code`.
    pub method: Option<String>,
    /// Seconds until a code can be shown again.
    pub retry_in: Option<u32>,
}

impl Update {
    /// From the `a{sv}` of the signal; `None` without `Role` and `Event`.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        if v.type_() != glib::VariantTy::VARDICT {
            return None;
        }
        let dict = glib::VariantDict::new(Some(v));
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        let boolean = |key: &str| dict.lookup::<bool>(key).ok().flatten();
        Some(Self {
            initiator: match string("Role")?.as_str() {
                "initiator" => true,
                "responder" => false,
                _ => return None,
            },
            event: string("Event")?,
            handle: dict.lookup::<u64>("Handle").ok().flatten(),
            reason: string("Reason"),
            peer_id: string("PeerId"),
            peer_name: string("PeerName"),
            peer_fingerprint: string("PeerFingerprintShort"),
            own_fingerprint: string("OwnFingerprintShort"),
            peer_confirmed: boolean("PeerConfirmed"),
            success: boolean("Success"),
            fresh_code: boolean("SuggestFreshCode").unwrap_or(false),
            method: string("Method"),
            retry_in: dict.lookup::<u32>("RetryIn").ok().flatten(),
        })
    }
}

/// A received copy that waits (`WaitingClips`). Its content is asked for separately.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waiting {
    pub id: String,
    /// Device ID of the sender.
    pub peer: String,
    /// Unix seconds.
    pub arrived: u64,
    /// A picture, else text.
    pub picture: bool,
    /// A password: never shown.
    pub sensitive: bool,
    /// Bytes; not said for a password.
    pub size: Option<u64>,
}

impl Waiting {
    /// `None` without an `Id` or with a kind that we do not know.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        Some(Self {
            id: string("Id").filter(|id| !id.is_empty())?,
            peer: string("Peer").unwrap_or_default(),
            arrived: dict.lookup::<u64>("Arrived").ok().flatten().unwrap_or(0),
            picture: match string("Kind")?.as_str() {
                "text" => false,
                "image" => true,
                _ => return None,
            },
            // Unsaid is not "harmless".
            sensitive: dict.lookup::<bool>("Sensitive").ok().flatten() != Some(false),
            size: dict.lookup::<u64>("Size").ok().flatten(),
        })
    }
}

/// Where a transfer of files stands (`State`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FileState {
    /// Incoming: the user here has to answer.
    Asking,
    #[default]
    Waiting,
    Running,
    Ended,
}

/// A transfer of files (`FileTransfers`, `FilesChanged`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Transfer {
    pub id: u64,
    /// Device ID of the other side.
    pub peer: String,
    pub incoming: bool,
    /// **Untrusted** and private: show them through [`crate::text`] only. Empty strings until
    /// the daemon has looked at the files.
    pub names: Vec<String>,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub done_files: u32,
    /// Incoming: where the files are stored.
    pub folder: Option<String>,
    pub state: FileState,
    /// Ended: how many files arrived.
    pub saved: usize,
    /// Ended: index in `names` and the reason for the others.
    pub failed: Vec<(u32, String)>,
}

impl std::fmt::Debug for Transfer {
    /// Without names and folder, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transfer")
            .field("id", &self.id)
            .field("incoming", &self.incoming)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Transfer {
    /// `None` without an `Id` or with a state that we do not know.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        let number = |key: &str| dict.lookup::<u64>(key).ok().flatten();
        let strings = |key: &str| {
            dict.lookup::<Vec<String>>(key)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        Some(Self {
            id: number("Id")?,
            peer: string("Peer").unwrap_or_default(),
            incoming: dict.lookup::<bool>("Incoming").ok().flatten()?,
            names: strings("Names"),
            total_bytes: number("TotalBytes").unwrap_or(0),
            done_bytes: number("DoneBytes").unwrap_or(0),
            done_files: dict.lookup::<u32>("DoneFiles").ok().flatten().unwrap_or(0),
            folder: string("Folder"),
            state: match string("State")?.as_str() {
                "asking" => FileState::Asking,
                "waiting" => FileState::Waiting,
                "running" => FileState::Running,
                "ended" => FileState::Ended,
                _ => return None,
            },
            saved: strings("Saved").len(),
            failed: dict
                .lookup::<Vec<(u32, String)>>("Failed")
                .ok()
                .flatten()
                .unwrap_or_default(),
        })
    }
}

/// The transfers in the reply of `FileTransfers` (`(aa{sv})`).
pub fn transfers_from_reply(reply: &glib::Variant) -> Vec<Transfer> {
    if reply.type_().as_str() != "(aa{sv})" {
        return Vec::new();
    }
    reply
        .child_value(0)
        .iter()
        .filter_map(|v| Transfer::from_variant(&v))
        .collect()
}

/// A folder this computer shares (`SharedFolders`). `Debug` shows neither name nor path.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SharedFolder {
    pub id: u32,
    /// What other devices see.
    pub name: String,
    /// Where it is.
    pub folder: String,
    /// The daemon found it gone, or another disk at its place. An older daemon does not say.
    pub unavailable: bool,
}

impl std::fmt::Debug for SharedFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SharedFolder({})", self.id)
    }
}

impl SharedFolder {
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let string = |key: &str| dict.lookup::<String>(key).ok().flatten();
        Some(Self {
            id: dict.lookup::<u32>("Id").ok().flatten()?,
            name: string("Name").unwrap_or_default(),
            folder: string("Folder").unwrap_or_default(),
            unavailable: dict.lookup::<bool>("Available").ok().flatten() == Some(false),
        })
    }
}

/// A file or folder of another device. The name is **untrusted** and private.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub folder: bool,
    pub size: u64,
    /// Unix milliseconds, 0: not known.
    pub modified_ms: i64,
    /// In the list of shared folders: the ID to look into it.
    pub id: u32,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("folder", &self.folder)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// The reply of `Browse`. `Debug` shows no names.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Folders first, then by name (the daemon sorts).
    pub entries: Vec<Entry>,
    pub more: bool,
    pub left_out: u32,
}

impl std::fmt::Debug for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listing")
            .field("entries", &self.entries.len())
            .field("more", &self.more)
            .field("left_out", &self.left_out)
            .finish()
    }
}

impl Listing {
    /// From an `a{sv}`; `None` without the entries.
    pub fn from_variant(v: &glib::Variant) -> Option<Self> {
        let dict = dictionary(v)?;
        let entries = dict
            .lookup::<Vec<(String, bool, u64, i64, u32)>>("Entries")
            .ok()
            .flatten()?;
        Some(Self {
            entries: entries
                .into_iter()
                .map(|(name, folder, size, modified_ms, id)| Entry {
                    name,
                    folder,
                    size,
                    modified_ms,
                    id,
                })
                .collect(),
            more: dict.lookup::<bool>("More").ok().flatten().unwrap_or(false),
            left_out: dict.lookup::<u32>("LeftOut").ok().flatten().unwrap_or(0),
        })
    }
}

/// Why the daemon did not do it. `why` is the daemon's sentence, which names no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub error: Error,
    pub why: Option<String>,
}

impl From<glib::Error> for Refusal {
    fn from(mut e: glib::Error) -> Self {
        let error = Error::from_name(gio::DBusError::remote_error(&e).as_deref());
        gio::DBusError::strip_remote_error(&mut e);
        Self {
            error,
            why: (error == Error::Refused).then(|| e.message().to_owned()),
        }
    }
}

/// Longer than the daemon's own limit of a minute for `Browse`.
const BROWSE_TIMEOUT_MS: i32 = 90_000;

/// Something changed on the daemon's side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The daemon appeared or went away.
    Owner,
    /// Properties changed.
    Properties,
    PeerChanged(Peer),
    PeerRemoved {
        id: String,
        /// The other device removed this one.
        by_peer: bool,
    },
    Status {
        detail: String,
    },
    Pairing(Update),
    /// The new code of our window, after a wrong one.
    PairingCode {
        code: Secret,
        expires_in: u32,
    },
    DeviceFound(FoundDevice),
    DeviceLost {
        id: String,
    },
    /// Files were offered, moved on or are over.
    Files(Transfer),
    /// The list of waiting copies changed.
    Waiting,
}

impl Event {
    /// From a signal of the interface; `None` for others and for malformed ones.
    pub fn from_signal(name: &str, args: &glib::Variant) -> Option<Self> {
        match name {
            "PeerChanged" if args.type_().as_str() == "(a{sv})" => {
                Peer::from_variant(&args.child_value(0)).map(Self::PeerChanged)
            }
            "PeerRemoved" => {
                let (id, reason) = args.get::<(String, String)>()?;
                Some(Self::PeerRemoved {
                    id,
                    by_peer: reason == "by-peer",
                })
            }
            "StatusChanged" => {
                let (_status, detail) = args.get::<(String, String)>()?;
                Some(Self::Status { detail })
            }
            "PairingUpdate" if args.type_().as_str() == "(a{sv})" => {
                Update::from_variant(&args.child_value(0)).map(Self::Pairing)
            }
            "PairingCode" => {
                let (code, expires_in) = args.get::<(String, u32)>()?;
                Some(Self::PairingCode {
                    code: Secret::new(code),
                    expires_in,
                })
            }
            "PairingDeviceFound" if args.type_().as_str() == "(a{sv})" => {
                FoundDevice::from_variant(&args.child_value(0)).map(Self::DeviceFound)
            }
            "PairingDeviceLost" => {
                let (id,) = args.get::<(String,)>()?;
                Some(Self::DeviceLost { id })
            }
            "FilesChanged" if args.type_().as_str() == "(a{sv})" => {
                Transfer::from_variant(&args.child_value(0)).map(Self::Files)
            }
            "WaitingClipsChanged" => Some(Self::Waiting),
            _ => None,
        }
    }
}

/// The daemon's properties that the window uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Properties {
    /// `starting`, `running`, `stopped`, `failed`; `None`: not known.
    pub status: Option<String>,
    pub paused: bool,
    /// `disabled`, `connecting`, `running`, `unavailable`.
    pub backend_state: String,
    /// Why nothing is listening, although sync runs ("where to sync"); empty: it is.
    pub silent: String,
}

/// A proxy of the daemon. It never starts the daemon by itself.
#[derive(Debug, Clone)]
pub struct Client(gio::DBusProxy);

impl Client {
    /// Connect to the session bus and follow the daemon's name.
    pub async fn connect() -> Result<Self, Error> {
        let proxy = gio::DBusProxy::for_bus_future(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_AUTO_START,
            None,
            BUS_NAME,
            OBJECT_PATH,
            INTERFACE,
        )
        .await?;
        Ok(Self(proxy))
    }

    /// Call `f` for every change, on the main thread.
    pub fn connect_events(&self, f: impl Fn(Event) + Clone + 'static) {
        let g = f.clone();
        self.0
            .connect_notify_local(Some("g-name-owner"), move |_, _| g(Event::Owner));
        let g = f.clone();
        self.0
            .connect_local("g-properties-changed", false, move |_| {
                g(Event::Properties);
                None
            });
        self.0.connect_local("g-signal", false, move |values| {
            // (proxy, sender, signal, parameters)
            let name = values.get(2)?.get::<String>().ok()?;
            let args = values.get(3)?.get::<glib::Variant>().ok()?;
            if let Some(event) = Event::from_signal(&name, &args) {
                f(event);
            }
            None
        });
    }

    /// The daemon owns its name.
    pub fn running(&self) -> bool {
        self.0.name_owner().is_some()
    }

    pub fn properties(&self) -> Properties {
        let get = |name| self.0.cached_property(name);
        Properties {
            status: get("Status").and_then(|v| v.get()),
            paused: get("Paused").and_then(|v| v.get()).unwrap_or(false),
            backend_state: get("BackendState")
                .and_then(|v| v.get())
                .unwrap_or_default(),
            silent: get("Silent").and_then(|v| v.get()).unwrap_or_default(),
        }
    }

    async fn call(
        &self,
        method: &str,
        args: Option<&glib::Variant>,
    ) -> Result<glib::Variant, Error> {
        Ok(self
            .0
            .call_future(method, args, gio::DBusCallFlags::NO_AUTO_START, -1)
            .await?)
    }

    pub async fn peers(&self) -> Result<Vec<Peer>, Error> {
        Ok(peers_from_reply(&self.call("Peers", None).await?))
    }

    pub async fn set_paused(&self, paused: bool) -> Result<(), Error> {
        self.call("SetPaused", Some(&(paused,).to_variant()))
            .await
            .map(drop)
    }

    /// The copies that wait. An older daemon has none: it fails.
    pub async fn waiting_clips(&self) -> Result<Vec<Waiting>, Error> {
        let reply = self.call("WaitingClips", None).await?;
        let list = first(&reply).ok_or(Error::Failed)?;
        if list.type_().as_str() != "aa{sv}" {
            return Err(Error::Failed);
        }
        Ok(list
            .iter()
            .filter_map(|v| Waiting::from_variant(&v))
            .collect())
    }

    /// The text of a waiting copy: private and **untrusted**.
    pub async fn waiting_text(&self, id: &str) -> Result<String, Error> {
        let reply = self
            .call("WaitingClipText", Some(&(id,).to_variant()))
            .await?;
        let (text,) = reply.get::<(String,)>().ok_or(Error::Failed)?;
        Ok(text)
    }

    /// The file of a waiting picture: **untrusted**.
    pub async fn waiting_image(&self, id: &str) -> Result<glib::Bytes, Error> {
        let reply = self
            .call("WaitingClipImage", Some(&(id,).to_variant()))
            .await?;
        let data = first(&reply).filter(|v| v.type_().as_str() == "ay");
        Ok(data.ok_or(Error::Failed)?.data_as_bytes())
    }

    pub async fn take_clip(&self, id: &str) -> Result<(), Error> {
        self.call("TakeClip", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    pub async fn discard_clip(&self, id: &str) -> Result<(), Error> {
        self.call("DiscardClip", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    pub async fn send_clipboard_now(&self) -> Result<(), Refusal> {
        self.0
            .call_future(
                "SendClipboardNow",
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                -1,
            )
            .await?;
        Ok(())
    }

    /// Set the grants: the daemon merges a partial change into what it knows, which may
    /// be behind the previous call. `files` only if the user chose it.
    pub async fn set_peer_grants(
        &self,
        id: &str,
        grants: Grants,
        files: Option<FileAccess>,
        browse: Option<bool>,
    ) -> Result<(), Error> {
        let mut changes: HashMap<&str, glib::Variant> = Grant::ALL
            .into_iter()
            .map(|g| (g.key(), grants.get(g).to_variant()))
            .collect();
        changes.insert("Send", grants.send.word().to_variant());
        changes.insert("Receive", grants.receive.word().to_variant());
        if let Some(files) = files {
            changes.insert("Files", files.word().to_variant());
        }
        if let Some(browse) = browse {
            changes.insert("Browse", browse.to_variant());
        }
        self.call("SetPeerGrants", Some(&(id, changes).to_variant()))
            .await
            .map(drop)
    }

    /// Offer the files at these absolute paths to a device.
    pub async fn send_files(&self, id: &str, paths: &[String]) -> Result<(), Error> {
        self.call("SendFiles", Some(&(id, paths).to_variant()))
            .await
            .map(drop)
    }

    /// The transfers that are not over. An older daemon has none: it fails.
    pub async fn file_transfers(&self) -> Result<Vec<Transfer>, Error> {
        Ok(transfers_from_reply(
            &self.call("FileTransfers", None).await?,
        ))
    }

    pub async fn answer_files(&self, transfer: u64, accept: bool) -> Result<(), Error> {
        self.call("AnswerFiles", Some(&(transfer, accept).to_variant()))
            .await
            .map(drop)
    }

    pub async fn cancel_files(&self, transfer: u64) -> Result<(), Error> {
        self.call("CancelFiles", Some(&(transfer,).to_variant()))
            .await
            .map(drop)
    }

    /// The folders this computer shares. An older daemon has none: it fails.
    pub async fn shared_folders(&self) -> Result<Vec<SharedFolder>, Error> {
        let reply = self.call("SharedFolders", None).await?;
        let list = first(&reply).ok_or(Error::Failed)?;
        if list.type_().as_str() != "aa{sv}" {
            return Err(Error::Failed);
        }
        Ok(list
            .iter()
            .filter_map(|v| SharedFolder::from_variant(&v))
            .collect())
    }

    /// Share the folder at this absolute path.
    pub async fn share_folder(&self, path: &str) -> Result<(), Refusal> {
        let args = (path,).to_variant();
        self.0
            .call_future(
                "ShareFolder",
                Some(&args),
                gio::DBusCallFlags::NO_AUTO_START,
                -1,
            )
            .await?;
        Ok(())
    }

    pub async fn unshare_folder(&self, id: u32) -> Result<(), Error> {
        self.call("UnshareFolder", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    /// Look into a device's shared folders: `folder` 0 and no `path` for the list of them.
    /// Dropping the future gives up on the answer.
    pub async fn browse(
        &self,
        peer: &str,
        folder: u32,
        path: &[String],
    ) -> Result<Listing, Refusal> {
        let args = (peer, folder, path).to_variant();
        let reply = self
            .0
            .call_future(
                "Browse",
                Some(&args),
                gio::DBusCallFlags::NO_AUTO_START,
                BROWSE_TIMEOUT_MS,
            )
            .await?;
        first(&reply)
            .and_then(|v| Listing::from_variant(&v))
            .ok_or(Refusal {
                error: Error::Failed,
                why: None,
            })
    }

    /// Copy files, by name and size as listed. It arrives as `FilesChanged`.
    pub async fn copy_files(
        &self,
        peer: &str,
        folder: u32,
        path: &[String],
        files: &[(String, u64)],
    ) -> Result<(), Error> {
        let args = (peer, folder, path, files).to_variant();
        self.call("CopyFiles", Some(&args)).await.map(drop)
    }

    pub async fn unpair(&self, id: &str) -> Result<(), Error> {
        self.call("Unpair", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    pub async fn settings(&self) -> Result<Settings, Error> {
        let reply = self.call("GetSettings", None).await?;
        first(&reply)
            .and_then(|v| Settings::from_variant(&v))
            .ok_or(Error::Failed)
    }

    /// One setting per call: the daemon takes all of a call or nothing.
    pub async fn set_setting(&self, change: &Change) -> Result<(), Refusal> {
        let changes = HashMap::from([change.entry()]);
        let args = (changes,).to_variant();
        let call = self
            .0
            .call_future(
                "SetSettings",
                Some(&args),
                gio::DBusCallFlags::NO_AUTO_START,
                -1,
            )
            .await;
        call.map(drop).map_err(|mut e| {
            let error = Error::from_name(gio::DBusError::remote_error(&e).as_deref());
            gio::DBusError::strip_remote_error(&mut e);
            // Why a folder cannot be used is the daemon's sentence; it names no file.
            let folder = matches!(change, Change::FileFolder(_)) && error == Error::InvalidSetting;
            Refusal {
                error,
                why: folder.then(|| {
                    let message = e.message();
                    let why = message.strip_prefix("invalid setting: ");
                    why.unwrap_or(message).to_owned()
                }),
            }
        })
    }

    pub async fn networks(&self) -> Result<Vec<Network>, Error> {
        Ok(networks_from_reply(&self.call("Networks", None).await?))
    }

    pub async fn add_network(&self, id: &str) -> Result<(), Error> {
        self.call("AddNetwork", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    pub async fn remove_network(&self, id: &str) -> Result<(), Error> {
        self.call("RemoveNetwork", Some(&(id,).to_variant()))
            .await
            .map(drop)
    }

    pub async fn diagnostics(&self) -> Result<Diagnostics, Error> {
        let reply = self.call("Diagnostics", None).await?;
        first(&reply)
            .and_then(|v| Diagnostics::from_variant(&v))
            .ok_or(Error::Failed)
    }

    pub async fn retry_backend(&self) -> Result<(), Error> {
        self.call("RetryBackend", None).await.map(drop)
    }

    /// The session bus, for services other than nibbled.
    pub(crate) fn connection(&self) -> gio::DBusConnection {
        self.0.connection()
    }

    /// Open a pairing window that we own: its link and the seconds it is valid.
    pub async fn open_pairing_window(&self) -> Result<(Secret, u32), Error> {
        let reply = self.call("OpenPairingWindow", None).await?;
        let (link, expires_in) = reply.get::<(String, u32)>().ok_or(Error::Failed)?;
        Ok((Secret::new(link), expires_in))
    }

    /// Open a window for an 8-digit code that we own: the code and the seconds it is valid.
    pub async fn open_pairing_code(&self) -> Result<(Secret, u32), Error> {
        let reply = self.call("OpenPairingCode", None).await?;
        let (code, expires_in) = reply.get::<(String, u32)>().ok_or(Error::Failed)?;
        Ok((Secret::new(code), expires_in))
    }

    /// Look for devices that show a code: the seconds until the daemon stops by itself.
    pub async fn start_finding_devices(&self) -> Result<u32, Error> {
        let reply = self.call("StartFindingDevices", None).await?;
        let (seconds,) = reply.get::<(u32,)>().ok_or(Error::Failed)?;
        Ok(seconds)
    }

    /// Stop looking. Sent like [`Self::cancel_pairing`].
    pub fn stop_finding_devices(&self) {
        self.send("StopFindingDevices");
    }

    /// Start an attempt with the addresses of one device and the code it shows.
    pub async fn pair_from_code(&self, addresses: &[String], code: &Secret) -> Result<u64, Error> {
        let args = (addresses, code.expose()).to_variant();
        let reply = self.call("PairFromCode", Some(&args)).await?;
        let (handle,) = reply.get::<(u64,)>().ok_or(Error::Failed)?;
        Ok(handle)
    }

    /// This computer's name, as other devices see it (empty: not known).
    pub fn own_name(&self) -> String {
        self.0
            .cached_property("Identity")
            .and_then(|v| dictionary(&v))
            .and_then(|d| d.lookup::<String>("Name").ok().flatten())
            .unwrap_or_default()
    }

    /// The first address at which other devices reach this computer.
    pub fn own_address(&self) -> Option<String> {
        let addresses = self.0.cached_property("ListeningAddresses")?;
        addresses.get::<Vec<String>>()?.into_iter().next()
    }

    /// Start an attempt with another device's link: the handle of its updates.
    pub async fn pair_from_link(&self, link: &Secret) -> Result<u64, Error> {
        let args = (link.expose(),).to_variant();
        let reply = self.call("PairFromLink", Some(&args)).await?;
        let (handle,) = reply.get::<(u64,)>().ok_or(Error::Failed)?;
        Ok(handle)
    }

    /// Close our window and stop our attempt. The call is on its way when this returns, so it
    /// also works when the program ends right after.
    pub fn cancel_pairing(&self) {
        self.send("CancelPairing");
    }

    /// A call without arguments whose answer nobody waits for.
    fn send(&self, method: &str) {
        self.0.call(
            method,
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
            gio::Cancellable::NONE,
            |_| (),
        );
        // Best effort: without the bus there is nothing to cancel.
        let _ = self.0.connection().flush_sync(gio::Cancellable::NONE);
    }

    /// Ask the bus to start the daemon (needs its D-Bus activation file).
    pub async fn start_service(&self) -> Result<(), Error> {
        self.0
            .connection()
            .call_future(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "StartServiceByName",
                Some(&(BUS_NAME, 0u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                -1,
            )
            .await?;
        Ok(())
    }
}

/// The only value of a reply.
fn first(reply: &glib::Variant) -> Option<glib::Variant> {
    (reply.is_container() && reply.n_children() == 1).then(|| reply.child_value(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(text: &str) -> glib::Variant {
        glib::Variant::parse(None, text).expect("test variant")
    }

    #[test]
    fn peers_tolerate_missing_and_wrong_keys() {
        let reply = variant(
            "([{'Id': <'a'>, 'Name': <'Pixel'>, 'Kind': <'phone'>, 'State': <'connected'>},
               {'Id': <'b'>, 'Name': <uint32 7>, 'Kind': <'toaster'>, 'Extra': <true>},
               {'Name': <'no id'>},
               {'Id': <''>}],)",
        );
        let peers = peers_from_reply(&reply);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].kind, Kind::Phone);
        assert_eq!(peers[0].state, PeerState::Connected);
        let full = Peer::from_variant(&variant(
            "{'Id': <'c'>, 'Fingerprint': <'ab-cd'>, 'LastSeen': <uint64 5>,
              'PairedAt': <uint32 9>, 'Send': <'manual'>, 'ReceiveSensitive': <true>,
              'Receive': <'sometimes'>}",
        ))
        .unwrap();
        assert_eq!(full.fingerprint, "ab-cd");
        assert_eq!((full.last_seen, full.paired_at), (5, 0));
        assert_eq!(
            full.grants,
            Grants {
                send: SendMode::Manual,
                ..Grants::default().with(Grant::ReceiveSensitive, true)
            }
        );
        assert_eq!(
            peers[1],
            Peer {
                id: "b".into(),
                ..Peer::default()
            }
        );
        assert!(peers_from_reply(&variant("('nope',)")).is_empty());
        assert!(peers_from_reply(&variant("()")).is_empty());
        assert_eq!(Peer::from_variant(&variant("'nope'")), None);
    }

    #[test]
    fn waiting_copies() {
        let get = |text| Waiting::from_variant(&variant(text));
        let w = get(
            "{'Id': <'x.1'>, 'Peer': <'x'>, 'Arrived': <uint64 5>, 'Kind': <'image'>,
              'Sensitive': <false>, 'Size': <uint64 9>}",
        )
        .unwrap();
        assert!(w.picture && !w.sensitive);
        assert_eq!((w.arrived, w.size), (5, Some(9)));
        // Without a word about it, nothing is shown.
        assert!(get("{'Id': <'x.1'>, 'Kind': <'text'>}").unwrap().sensitive);
        assert_eq!(get("{'Id': <'x.1'>, 'Kind': <'video'>}"), None);
        assert_eq!(get("{'Kind': <'text'>}"), None);
        assert_eq!(
            Event::from_signal("WaitingClipsChanged", &variant("()")),
            Some(Event::Waiting)
        );
    }

    #[test]
    fn signals() {
        assert_eq!(
            Event::from_signal("PeerRemoved", &variant("('a', 'by-peer')")),
            Some(Event::PeerRemoved {
                id: "a".into(),
                by_peer: true
            })
        );
        assert_eq!(
            Event::from_signal("StatusChanged", &variant("('failed', 'no port')")),
            Some(Event::Status {
                detail: "no port".into()
            })
        );
        assert!(matches!(
            Event::from_signal("PeerChanged", &variant("({'Id': <'a'>},)")),
            Some(Event::PeerChanged(_))
        ));
        for (name, args) in [
            ("PeerChanged", "('a',)"),
            ("PeerChanged", "()"),
            ("PeerRemoved", "(1, 2)"),
            ("StatusChanged", "('x',)"),
            ("Other", "()"),
        ] {
            assert_eq!(Event::from_signal(name, &variant(args)), None, "{name}");
        }
    }

    #[test]
    fn pairing_updates() {
        let link = Secret::new("nibble://pair?s=verysecret".into());
        assert!(!format!("{link:?}").contains("verysecret"));
        let update = Event::from_signal(
            "PairingUpdate",
            &variant(
                "({'Role': <'initiator'>, 'Event': <'finished'>, 'Handle': <uint64 3>,
                   'Success': <true>, 'PeerConfirmed': <false>},)",
            ),
        );
        let Some(Event::Pairing(update)) = update else {
            panic!("{update:?}");
        };
        assert!(update.initiator);
        assert_eq!(
            (update.handle, update.success, update.peer_confirmed),
            (Some(3), Some(true), Some(false))
        );
        for bad in [
            "({'Event': <'x'>},)",
            "({'Role': <'admin'>, 'Event': <'x'>},)",
            "()",
        ] {
            assert_eq!(Event::from_signal("PairingUpdate", &variant(bad)), None);
        }
    }

    #[test]
    fn code_signals() {
        let code = Event::from_signal("PairingCode", &variant("('1234 5678', uint32 120)"));
        assert!(
            matches!(&code, Some(Event::PairingCode { code, expires_in: 120 })
            if code.expose() == "1234 5678")
        );
        assert!(!format!("{code:?}").contains("5678"));
        let found = Event::from_signal(
            "PairingDeviceFound",
            &variant(
                "({'Id': <'x'>, 'Name': <'PC'>, 'Kind': <'laptop'>,
                   'Addresses': <['192.0.2.1:5']>},)",
            ),
        );
        assert!(matches!(&found, Some(Event::DeviceFound(d))
            if d.kind == Kind::Laptop && d.addresses == ["192.0.2.1:5"]));
        for bad in ["({'Id': <'x'>},)", "({'Addresses': <['a:1']>},)", "('x',)"] {
            assert_eq!(
                Event::from_signal("PairingDeviceFound", &variant(bad)),
                None
            );
        }
        assert_eq!(
            Event::from_signal("PairingDeviceLost", &variant("('x',)")),
            Some(Event::DeviceLost { id: "x".into() })
        );
    }

    #[test]
    fn settings_and_diagnostics_tolerate_missing_and_wrong_keys() {
        let s = Settings::from_variant(&variant(
            "{'Name': <'pc'>, 'TextCapBytes': <uint32 2048>, 'Tray': <'yes'>,
              'SyncSensitive': <true>}",
        ))
        .unwrap();
        assert_eq!(
            s,
            Settings {
                name: "pc".into(),
                text_cap_bytes: 2048,
                sync_sensitive: true,
                ..Settings::default()
            }
        );
        let d = Diagnostics::from_variant(&variant(
            "{'ListeningPort': <uint16 5>, 'ListeningAddresses': <['a:5']>, 'LastErrors': <7>,
              'Sessions': <[{'Peer': <'x'>, 'Remote': <'r'>}, {'Peer': <'y'>},
                {'Peer': <'z'>, 'Remote': <'s'>, 'Via': <'TCP'>}]>}",
        ))
        .unwrap();
        assert_eq!(d.listening_port, 5);
        assert_eq!(d.listening_addresses, ["a:5"]);
        let session = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert_eq!(
            d.sessions,
            [session("x", "r", ""), session("z", "s", "TCP")]
        );
        assert!(d.last_errors.is_empty());
        assert_eq!(Settings::from_variant(&variant("'no'")), None);
        assert_eq!(Diagnostics::from_variant(&variant("7")), None);
    }

    #[test]
    fn files() {
        let peer = |text| Peer::from_variant(&variant(text)).unwrap().files;
        assert_eq!(
            peer("{'Id': <'a'>, 'Files': <'ask'>}"),
            Some(FileAccess::Ask)
        );
        // An older daemon, and a word from a newer one.
        assert_eq!(peer("{'Id': <'a'>}"), None);
        assert_eq!(peer("{'Id': <'a'>, 'Files': <'maybe'>}"), None);
        let event = Event::from_signal(
            "FilesChanged",
            &variant(
                "({'Id': <uint64 4>, 'Peer': <'x'>, 'Incoming': <true>,
                   'Names': <['secret.pdf', 'b']>, 'TotalBytes': <uint64 9>,
                   'State': <'ended'>, 'Folder': <'/secret'>, 'Saved': <['secret.pdf']>,
                   'Failed': <[(uint32 1, 'cancelled')]>},)",
            ),
        );
        let Some(Event::Files(t)) = event else {
            panic!("{event:?}");
        };
        assert!(t.incoming && t.state == FileState::Ended);
        assert_eq!((t.id, t.saved, t.total_bytes), (4, 1, 9));
        assert_eq!(t.failed, [(1, "cancelled".to_owned())]);
        assert!(!format!("{t:?}").contains("secret"));
        for bad in [
            "({'Id': <uint64 4>},)",
            "({'Id': <uint64 4>, 'Incoming': <true>, 'State': <'new'>},)",
            "('x',)",
        ] {
            assert_eq!(Event::from_signal("FilesChanged", &variant(bad)), None);
        }
    }

    #[test]
    fn folders_and_listings() {
        let peer = |text| Peer::from_variant(&variant(text)).unwrap();
        let p = peer("{'Id': <'a'>, 'Browse': <false>, 'MayBrowse': <true>}");
        assert_eq!((p.browse, p.may_browse), (Some(false), Some(true)));
        let p = peer("{'Id': <'a'>, 'MayBrowse': <'yes'>}");
        assert_eq!((p.browse, p.may_browse), (None, None));
        let folder = SharedFolder::from_variant(&variant(
            "{'Id': <uint32 7>, 'Name': <'secret'>, 'Folder': <'/secret'>}",
        ))
        .unwrap();
        assert!(!format!("{folder:?}").contains("secret"));
        assert!(!folder.unavailable);
        let gone = variant("{'Id': <uint32 7>, 'Available': <false>}");
        assert!(SharedFolder::from_variant(&gone).unwrap().unavailable);
        let listing = Listing::from_variant(&variant(
            "{'Entries': <[('secret', true, uint64 0, int64 5, uint32 7),
                ('b', false, uint64 3, int64 0, uint32 0)]>,
              'More': <true>, 'LeftOut': <uint32 2>}",
        ))
        .unwrap();
        assert_eq!(
            (listing.entries.len(), listing.more, listing.left_out),
            (2, true, 2)
        );
        assert!(listing.entries[0].folder && listing.entries[0].id == 7);
        assert_eq!(listing.entries[1].size, 3);
        assert!(!format!("{listing:?}").contains("secret"));
        assert_eq!(Listing::from_variant(&variant("{'More': <true>}")), None);
        assert_eq!(
            SharedFolder::from_variant(&variant("{'Name': <'x'>}")),
            None
        );
    }

    #[test]
    fn error_names() {
        let named = |n| Error::from_name(Some(n));
        assert_eq!(
            named("io.github.mrgryzon.Nibble.Error.OwnLink"),
            Error::OwnLink
        );
        assert_eq!(
            named("io.github.mrgryzon.Nibble.Error.Paused"),
            Error::Paused
        );
        assert_eq!(
            named("io.github.mrgryzon.Nibble.Error.Newer"),
            Error::Failed
        );
        assert_eq!(
            named("org.freedesktop.DBus.Error.UnknownMethod"),
            Error::Failed
        );
        assert_eq!(Error::from_name(None), Error::Unreachable);
    }
}

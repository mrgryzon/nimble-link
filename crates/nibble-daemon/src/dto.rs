// SPDX-License-Identifier: GPL-3.0-or-later
//! D-Bus value types of `io.github.mrgryzon.Nibble.Daemon1` (docs/desktop/dbus-api.md).
//!
//! Records are `a{sv}` dictionaries with PascalCase keys, so fields can be added without
//! breaking clients; optional fields are left out when unset. None of them carries clipboard
//! content, a content hash, a secret, a pairing link or a code.

use crate::daemon::NetworkEntry;
use std::collections::HashMap;
use std::time::Duration;

use nibble_core::pairing::{InitiatorEvent, PairedInfo, ResponderEvent};
use nibble_core::{
    DeviceIdentity, DeviceKind, FilePhase, FileTransfer, Listing, PairingDevice, PairingUpdate,
    PeerInfo, PeerState, RemovalReason, SessionDiag, SharedFolder, WaitingClip,
};
use zbus::{DeserializeDict, SerializeDict, Type};

/// The name of a device kind.
pub fn kind_name(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Phone => "phone",
        DeviceKind::Tablet => "tablet",
        DeviceKind::Desktop => "desktop",
        DeviceKind::Laptop => "laptop",
        _ => "unspecified",
    }
}

/// The name of a peer state.
pub fn state_name(s: PeerState) -> &'static str {
    match s {
        PeerState::Connected => "connected",
        PeerState::Unconfirmed => "unconfirmed",
        PeerState::Offline => "offline",
    }
}

/// The name of a removal reason.
pub fn removal_name(r: RemovalReason) -> &'static str {
    match r {
        RemovalReason::Local => "local",
        RemovalReason::ByPeer => "by-peer",
    }
}

/// This device (property `Identity`).
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct IdentityDto {
    /// Device ID (26 base32 characters, lower case).
    pub device_id: String,
    /// Fingerprint, full form.
    pub fingerprint: String,
    /// Fingerprint, short form.
    pub fingerprint_short: String,
    /// Display name.
    pub name: String,
    /// `desktop`, `laptop`, `phone`, `tablet` or `unspecified`.
    pub kind: String,
}

impl From<&DeviceIdentity> for IdentityDto {
    fn from(i: &DeviceIdentity) -> Self {
        Self {
            device_id: i.device_id.to_string(),
            fingerprint: i.fingerprint.clone(),
            fingerprint_short: i.fingerprint_short.clone(),
            name: i.name.clone(),
            kind: kind_name(i.kind).into(),
        }
    }
}

/// A paired device.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct PeerDto {
    /// Device ID.
    pub id: String,
    /// Display name from the peer: **untrusted**, strip control and bidi characters before
    /// showing it.
    pub name: String,
    /// Device kind as the peer reported it.
    pub kind: String,
    /// Fingerprint, full form.
    pub fingerprint: String,
    /// Fingerprint, short form.
    pub fingerprint_short: String,
    /// `connected`, `unconfirmed` or `offline`.
    pub state: String,
    /// Last session start or end, Unix seconds (0: never).
    pub last_seen: u64,
    /// Paired at, Unix seconds.
    pub paired_at: u64,
    /// Which of our items it gets: `auto`, `manual` (only what is sent by hand) or `never`.
    pub send: String,
    /// What happens with its items: `auto`, `ask` or `never`.
    pub receive: String,
    /// We send it sensitive items (opt-in).
    pub send_sensitive: bool,
    /// We accept sensitive items from it (opt-in).
    pub receive_sensitive: bool,
    /// What happens with files it sends: `save`, `ask` or `off`.
    pub files: String,
    /// It may look through the shared folders (opt-in).
    pub browse: bool,
    /// Whether we may look through its shared folders. Absent: not connected, or it does not know
    /// browsing.
    pub may_browse: Option<bool>,
}

impl From<&PeerInfo> for PeerDto {
    fn from(p: &PeerInfo) -> Self {
        Self {
            id: p.id.to_string(),
            name: p.name.clone(),
            kind: kind_name(p.kind).into(),
            fingerprint: p.fingerprint.clone(),
            fingerprint_short: p.fingerprint_short.clone(),
            state: state_name(p.state).into(),
            last_seen: p.last_seen_unix.unwrap_or(0),
            paired_at: p.paired_at_unix,
            send: p.grants.send.as_str().into(),
            receive: p.grants.recv.as_str().into(),
            send_sensitive: p.grants.send_sensitive,
            receive_sensitive: p.grants.recv_sensitive,
            files: p.files.as_str().into(),
            browse: p.browse,
            may_browse: p.may_browse,
        }
    }
}

/// A device that shows a pairing code (signal `PairingDeviceFound`). **Untrusted.**
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct PairingDeviceDto {
    /// Identifies the entry until `PairingDeviceLost`.
    pub id: String,
    /// What it calls itself (cleaned, at most 64 bytes, may be empty).
    pub name: String,
    /// `phone`, `tablet`, `desktop`, `laptop`, or another word, or empty.
    pub kind: String,
    /// For `PairFromCode`.
    pub addresses: Vec<String>,
}

impl From<&PairingDevice> for PairingDeviceDto {
    fn from(d: &PairingDevice) -> Self {
        Self {
            id: d.instance.to_string(),
            name: d.name.clone(),
            kind: d.kind.clone(),
            addresses: d.addrs.iter().map(ToString::to_string).collect(),
        }
    }
}

/// Pairing progress (signal `PairingUpdate`). Never contains the pairing link or code.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct PairingDto {
    /// `responder` (our window) or `initiator` (`PairFromLink`, `PairFromCode`).
    pub role: String,
    /// See docs/desktop/dbus-api.md: `window-opened`, `window-failed`, `code-renewed`,
    /// `refused`, `rejected`, `authenticated`, `paired`, `failed`, `window-closed`,
    /// `connected`, `finished`.
    pub event: String,
    /// The handle of `PairFromLink` or `PairFromCode` (initiator).
    pub handle: Option<u64>,
    /// The window (responder).
    pub window: Option<u64>,
    /// Why (a reason code or message; no secrets).
    pub reason: Option<String>,
    /// The other device's ID, once known.
    pub peer_id: Option<String>,
    /// The other device's name (untrusted), once paired.
    pub peer_name: Option<String>,
    /// The other device's short fingerprint, once paired.
    pub peer_fingerprint_short: Option<String>,
    /// Our short fingerprint, once paired (both screens show both).
    pub own_fingerprint_short: Option<String>,
    /// Initiator: the other side confirmed it stored us (false: "check the other screen").
    pub peer_confirmed: Option<bool>,
    /// Success.
    pub success: Option<bool>,
    /// Seconds until the window's secret expires.
    pub expires_in: Option<u32>,
    /// What the window shows: `link` or `code`.
    pub method: Option<String>,
    /// `window-failed` after too many wrong codes: seconds until a code can be shown again.
    pub retry_in: Option<u32>,
    /// Suggest scanning a fresh code (`AUTH_FAILED`).
    pub suggest_fresh_code: Option<bool>,
}

/// Whole seconds, rounded up.
pub(crate) fn secs(d: Duration) -> u32 {
    u32::try_from(d.as_millis().div_ceil(1000)).unwrap_or(u32::MAX)
}

fn dbg_name(v: &impl std::fmt::Debug) -> String {
    // `PairRejectReason::AuthFailed` -> "AuthFailed"; enum names, never data.
    let s = format!("{v:?}");
    s.rsplit("::").next().unwrap_or(&s).to_owned()
}

fn with_paired(mut d: PairingDto, info: &PairedInfo) -> PairingDto {
    d.peer_id = Some(info.peer.pk.device_id().to_string());
    d.peer_name = Some(info.peer.name.clone());
    d.peer_fingerprint_short = Some(info.peer_fingerprint.short());
    d.own_fingerprint_short = Some(info.own_fingerprint.short());
    d.peer_confirmed = Some(info.peer_confirmed);
    d.success = Some(true);
    d
}

impl PairingDto {
    fn responder(event: &str) -> Self {
        Self {
            role: "responder".into(),
            event: event.into(),
            ..Self::default()
        }
    }

    /// The signal for a core pairing update, or `None` for updates that are not broadcast
    /// (the responder's duplicate `WindowOpened`; found devices have their own signals).
    pub fn from_update(u: &PairingUpdate) -> Option<Self> {
        Some(match u {
            PairingUpdate::WindowOpened { expires_in, .. } => Self {
                expires_in: Some(secs(*expires_in)),
                method: Some("link".into()),
                ..Self::responder("window-opened")
            },
            PairingUpdate::Code {
                expires_in,
                renewed,
                ..
            } => Self {
                expires_in: Some(secs(*expires_in)),
                method: Some("code".into()),
                ..Self::responder(if *renewed {
                    "code-renewed"
                } else {
                    "window-opened"
                })
            },
            PairingUpdate::DeviceFound(_) | PairingUpdate::DeviceLost { .. } => return None,
            PairingUpdate::WindowFailed { error, retry_in } => Self {
                reason: Some(error.clone()),
                retry_in: retry_in.map(secs),
                success: Some(false),
                ..Self::responder("window-failed")
            },
            PairingUpdate::Responder(ev) => match ev {
                // The core sends `PairingUpdate::WindowOpened` and `Code`.
                ResponderEvent::WindowOpened { .. } | ResponderEvent::NewCode { .. } => {
                    return None;
                }
                ResponderEvent::Refused { reason, .. } => Self {
                    reason: Some(dbg_name(reason)),
                    ..Self::responder("refused")
                },
                ResponderEvent::Rejected { reason, .. } => Self {
                    reason: Some(dbg_name(reason)),
                    ..Self::responder("rejected")
                },
                ResponderEvent::Authenticated { peer, .. } => Self {
                    peer_id: Some(peer.device_id().to_string()),
                    ..Self::responder("authenticated")
                },
                ResponderEvent::Paired { window, info } => with_paired(
                    Self {
                        window: Some(*window),
                        ..Self::responder("paired")
                    },
                    info,
                ),
                ResponderEvent::Failed { reason, .. } => Self {
                    reason: Some(dbg_name(reason)),
                    success: Some(false),
                    ..Self::responder("failed")
                },
                ResponderEvent::WindowClosed { window, reason } => Self {
                    window: Some(*window),
                    reason: Some(dbg_name(reason)),
                    ..Self::responder("window-closed")
                },
            },
            PairingUpdate::Initiator { handle, event } => {
                let base = Self {
                    role: "initiator".into(),
                    handle: Some(handle.0),
                    ..Self::default()
                };
                match event {
                    InitiatorEvent::Connected { peer } => Self {
                        event: "connected".into(),
                        peer_id: Some(peer.to_string()),
                        ..base
                    },
                    InitiatorEvent::Authenticated { peer } => Self {
                        event: "authenticated".into(),
                        peer_id: Some(peer.to_string()),
                        ..base
                    },
                    InitiatorEvent::Finished(Ok(info)) => with_paired(
                        Self {
                            event: "finished".into(),
                            ..base
                        },
                        info,
                    ),
                    InitiatorEvent::Finished(Err(f)) => Self {
                        event: "finished".into(),
                        reason: Some(f.to_string()),
                        success: Some(false),
                        suggest_fresh_code: Some(f.suggest_fresh_code()),
                        ..base
                    },
                }
            }
        })
    }
}

/// A received copy that waits (`WaitingClips`). Never its content.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct WaitingDto {
    /// For `TakeClip`, `DiscardClip`, `WaitingClipText` and `WaitingClipImage`.
    pub id: String,
    /// Device ID of the sender.
    pub peer: String,
    /// When it arrived, Unix seconds.
    pub arrived: u64,
    /// `text` or `image`.
    pub kind: String,
    /// A password or similar: its content is not handed out.
    pub sensitive: bool,
    /// Bytes. Absent for a password: its length is its business.
    pub size: Option<u64>,
}

impl From<&WaitingClip> for WaitingDto {
    fn from(w: &WaitingClip) -> Self {
        Self {
            id: w.id.to_string(),
            peer: w.from.to_string(),
            arrived: w.arrived_unix,
            kind: if w.image_format().is_some() {
                "image"
            } else {
                "text"
            }
            .into(),
            sensitive: w.sensitive,
            size: (!w.sensitive).then(|| w.size()),
        }
    }
}

/// Files on their way (`FileTransfers`, signal `FilesChanged`).
#[derive(Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct TransferDto {
    /// For `AnswerFiles` and `CancelFiles`.
    pub id: u64,
    /// Device ID of the other side.
    pub peer: String,
    /// We receive.
    pub incoming: bool,
    /// The names (private, and **untrusted** if incoming: show them as plain text). Empty names
    /// until the files were looked at.
    pub names: Vec<String>,
    /// Bytes of all files.
    pub total_bytes: u64,
    /// Bytes that have arrived.
    pub done_bytes: u64,
    /// Files that are over.
    pub done_files: u32,
    /// Where incoming files are stored.
    pub folder: Option<String>,
    /// `asking`, `waiting`, `running` or `ended`.
    pub state: String,
    /// `ended`: the names of the files that arrived, as they were stored.
    pub saved: Option<Vec<String>>,
    /// `ended`: index in `Names` and reason (for the user) of the others.
    pub failed: Option<Vec<(u32, String)>>,
}

// Names of files are private.
impl std::fmt::Debug for TransferDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferDto")
            .field("id", &self.id)
            .field("incoming", &self.incoming)
            .field("state", &self.state)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl From<&FileTransfer> for TransferDto {
    fn from(t: &FileTransfer) -> Self {
        let (state, saved, failed) = match &t.phase {
            FilePhase::Asking => ("asking", None, None),
            FilePhase::Waiting => ("waiting", None, None),
            FilePhase::Running => ("running", None, None),
            FilePhase::Ended { saved, failed } => (
                "ended",
                Some(saved.clone()),
                Some(
                    failed
                        .iter()
                        .map(|(i, why)| (*i, why.to_string()))
                        .collect(),
                ),
            ),
        };
        Self {
            id: t.id.0,
            peer: t.peer.to_string(),
            incoming: t.incoming,
            names: t.names.clone(),
            total_bytes: t.total_bytes,
            done_bytes: t.done_bytes,
            done_files: t.done_files,
            folder: t.folder.clone(),
            state: state.into(),
            saved,
            failed,
        }
    }
}

/// A folder this device shares (`SharedFolders`, `ShareFolder`).
#[derive(Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct SharedFolderDto {
    /// For `UnshareFolder`.
    pub id: u32,
    /// What other devices see.
    pub name: String,
    /// Where it is, without symbolic links. Other devices never learn it.
    pub folder: String,
    /// A request would find it now.
    pub available: bool,
}

impl std::fmt::Debug for SharedFolderDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SharedFolderDto({})", self.id)
    }
}

impl From<&SharedFolder> for SharedFolderDto {
    fn from(f: &SharedFolder) -> Self {
        Self {
            id: f.id,
            name: f.name.clone(),
            folder: f.location.clone(),
            available: true,
        }
    }
}

/// What is in a shared folder of another device (`Browse`).
#[derive(Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct ListingDto {
    /// Name (private and **untrusted**: show it as plain text), whether it is a folder, bytes, time of
    /// the last change (Unix milliseconds, 0: not known), and in the list of shared folders its ID.
    pub entries: Vec<(String, bool, u64, i64, u32)>,
    /// The folder has more than this.
    pub more: bool,
    /// Files and folders that are not shown because of their names.
    pub left_out: u32,
}

impl std::fmt::Debug for ListingDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListingDto")
            .field("entries", &self.entries.len())
            .field("more", &self.more)
            .field("left_out", &self.left_out)
            .finish()
    }
}

impl From<Listing> for ListingDto {
    fn from(l: Listing) -> Self {
        Self {
            entries: l
                .entries
                .into_iter()
                .map(|e| (e.name, e.folder, e.size, e.modified_ms, e.id))
                .collect(),
            more: l.more,
            left_out: l.left_out,
        }
    }
}

/// One live session (in `Diagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct SessionDto {
    /// Peer device ID.
    pub peer: String,
    /// Remote address.
    pub remote: String,
    /// `UDP`, or `TCP` where UDP is blocked.
    pub via: String,
    /// We dialed.
    pub we_dialed: bool,
    /// Since, Unix seconds.
    pub since: u64,
}

impl From<&SessionDiag> for SessionDto {
    fn from(s: &SessionDiag) -> Self {
        Self {
            peer: s.peer.to_string(),
            remote: s.remote.to_string(),
            via: s.via.to_string(),
            we_dialed: s.we_dialed,
            since: s.since_unix,
        }
    }
}

/// Per-peer counters (in `Diagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct PeerCountersDto {
    /// Peer device ID.
    pub peer: String,
    /// Counters by name (`OffersSent`, `OffersReceived`, `ForeignOffers`, `Applied`,
    /// `PullsServed`, `PullsStarted`, `Sessions`, `BrowseRequests`, `LastBrowse`).
    pub counters: HashMap<String, u64>,
}

/// `Diagnostics()`: a snapshot for the diagnostics screen and bug reports. Never content.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct DiagnosticsDto {
    /// `nibbled` version.
    pub version: String,
    /// The core is running.
    pub running: bool,
    /// Core status (`starting`, `running`, `stopped`, `failed`).
    pub status: String,
    /// Why nothing is listening although the core runs: empty, `waiting-for-device` or
    /// `network-not-chosen`.
    pub silent: String,
    /// Bound address (empty: not bound).
    pub local_address: String,
    /// The port the endpoint listens on (0: not listening).
    pub listening_port: u16,
    /// The per-install port is in use (false: it was busy and an ephemeral port is used).
    pub per_install_port: bool,
    /// It also listens for TCP on that port (false: another program has it).
    pub tcp_listening: bool,
    /// Live sessions.
    pub sessions: Vec<SessionDto>,
    /// Per-peer counters for peers with activity this run.
    pub peer_counters: Vec<PeerCountersDto>,
    /// Local items created this run.
    pub local_items: u64,
    /// TLS pin failures this run.
    pub pin_failures: u64,
    /// Recent warnings and errors of the core (no content).
    pub last_errors: Vec<String>,
    /// Transport counters by name.
    pub transport: HashMap<String, u64>,
    /// Clipboard backend (short name; empty: none).
    pub backend: String,
    /// `disabled`, `connecting`, `running` or `unavailable`.
    pub backend_state: String,
    /// X11 inside a Wayland session.
    pub backend_degraded: bool,
    /// Last backend error (empty: none).
    pub backend_error: String,
    /// Clipboard glue counters by name.
    pub clipboard: HashMap<String, u64>,
    /// "Sync" is off.
    pub paused: bool,
    /// `secret-service` or `file`.
    pub secret_store: String,
    /// Why the file store is used (empty with the Secret Service).
    pub secret_store_reason: String,
    /// The netlink monitor runs (network changes are noticed at once).
    pub network_monitor: bool,
    /// Where peers can reach the endpoint (`ip:port`; see the `ListeningAddresses` property).
    pub listening_addresses: Vec<String>,
    /// The interface filter is on.
    pub interface_filter: bool,
    /// The interface addresses that count as local (`name address/prefix`).
    pub interfaces: Vec<String>,
}

/// `GetSettings()`.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct SettingsDto {
    /// Device name (≤ 64 bytes).
    pub name: String,
    /// Extra local prefixes (CIDR), e.g. a VPN (03 §3.1).
    pub extra_local_prefixes: Vec<String>,
    /// "Sync" is off.
    pub paused: bool,
    /// Sync password-manager copies (05 §5.8, default off).
    pub sync_sensitive: bool,
    /// Largest local text read, bytes (1 KiB–1 MiB).
    pub text_cap_bytes: u32,
    /// Send and receive images (up to 20 MiB).
    pub sync_images: bool,
    /// `auto`, `ext`, `wlr`, `x11`, `portal`, `fake`, `none`.
    pub backend: String,
    /// Desktop notifications.
    pub notifications: bool,
    /// A notification of a waiting copy shows the start of its text.
    pub notification_text: bool,
    /// Show the tray icon (needs the `tray` build feature and a status-notifier host).
    pub tray: bool,
    /// After GNOME's "stop sharing", stay stopped also when the daemon starts again.
    pub stay_stopped: bool,
    /// Where to sync: `every`, `found` or `chosen`.
    pub sync_on: String,
    /// The folder for received files. Set it to an existing one, or to `""` for the default.
    pub file_folder: String,
}

/// An entry of `Networks()`.
#[derive(Debug, Clone, Default, PartialEq, Eq, SerializeDict, DeserializeDict, Type)]
#[zbus(signature = "a{sv}", rename_all = "PascalCase")]
pub struct NetworkDto {
    /// Identifier for `AddNetwork` and `RemoveNetwork`.
    pub id: String,
    /// The Wi-Fi name, or "Wired network (...)". Private, and **untrusted**: strip control and
    /// bidi characters before showing it.
    pub name: String,
    /// The interface that is on it (empty: we are not).
    pub interface: String,
    /// It is one of the chosen networks.
    pub chosen: bool,
    /// We are on it now.
    pub current: bool,
}

impl From<NetworkEntry> for NetworkDto {
    fn from(n: NetworkEntry) -> Self {
        Self {
            id: n.id,
            name: n.name,
            interface: n.interface,
            chosen: n.chosen,
            current: n.current,
        }
    }
}

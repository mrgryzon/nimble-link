// SPDX-License-Identifier: GPL-3.0-or-later
//! The D-Bus API: object [`OBJECT_PATH`], interface [`INTERFACE`] on the **session bus**,
//! well-known name [`BUS_NAME`] (docs/desktop/dbus-api.md; introspection in
//! `dbus/io.github.mrgryzon.Nibble.Daemon1.xml`, checked against the real one in a test).
//!
//! # Exposure (for SR3)
//!
//! - Session bus only. Every method call and property read is checked: the caller's Unix UID
//!   (`GetConnectionUnixUser` from the bus) must equal ours, else
//!   `io.github.mrgryzon.Nibble.Error.AccessDenied` ([`Access`]).
//! - No clipboard content, content hash or secret is ever sent, in replies or signals.
//! - The pairing link (it contains the pairing secret, 02 §2.1) and the 8-digit code leave the
//!   daemon only as the reply to the caller of `OpenPairingWindow` or `OpenPairingCode`, and,
//!   when a wrong attempt used up the code, as the `PairingCode` signal **unicast** to that
//!   caller's unique name. Any process of the same user can open a window itself, so this
//!   protects them from other users, not from the user's own processes (which could read the
//!   daemon's files anyway).
//! - `PairFromLink` and `PairFromCode` receive a secret: it is passed to the core and never
//!   logged.
//! - `SendFiles` reads any file the daemon can read and sends it to a paired device: the same
//!   user's processes can read these files anyway.
//! - `ShareFolder` lets paired devices read a folder; the same goes for that. `Browse` answers only its
//!   caller: what other devices have is not broadcast.
//! - Signals are broadcast to the session bus (same user): peer names, device IDs, item IDs,
//!   names of files, states. Item IDs are not secret (05 §5.1).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nibble_clipboard::BoxFuture;
use nibble_core::{DeviceId, RemovalReason, TransferId};
use tokio::sync::mpsc;
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedVariant, interface};
use zeroize::Zeroizing;

use crate::daemon::{Daemon, DaemonError, SettingsChange, parse_grants};
use crate::dto::{
    DiagnosticsDto, IdentityDto, ListingDto, NetworkDto, PairingDeviceDto, PairingDto, PeerDto,
    SettingsDto, SharedFolderDto, TransferDto, WaitingDto, removal_name,
};

/// The well-known bus name.
pub const BUS_NAME: &str = "io.github.mrgryzon.Nibble.Daemon1";
/// The object path.
pub const OBJECT_PATH: &str = "/io/github/mrgryzon/Nibble/Daemon1";
/// The interface name.
pub const INTERFACE: &str = "io.github.mrgryzon.Nibble.Daemon1";
/// The checked-in introspection data of [`INTERFACE`].
pub const INTROSPECTION_XML: &str = include_str!("../dbus/io.github.mrgryzon.Nibble.Daemon1.xml");

/// Errors of the API: `io.github.mrgryzon.Nibble.Error.<Name>`, with a message.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "io.github.mrgryzon.Nibble.Error")]
pub enum Error {
    /// A zbus error.
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The caller is not this user.
    AccessDenied(String),
    /// The core is not running.
    NotRunning(String),
    Paused(String),
    /// Not a valid pairing link (the link is never echoed).
    InvalidLink(String),
    /// The link is this device's own.
    OwnLink(String),
    /// Not 8 digits (the code is never echoed).
    InvalidCode(String),
    /// Too many wrong codes: no code can be shown for a while (a link can).
    PairingLocked(String),
    /// A pairing attempt is already running.
    PairingBusy(String),
    /// No such peer.
    UnknownPeer(String),
    /// Not a valid address.
    InvalidAddress(String),
    /// A malformed argument (device ID, dictionary key or value type).
    InvalidArgument(String),
    /// A setting value is out of range.
    InvalidSetting(String),
    /// The core did not answer in time.
    Timeout(String),
    /// No clipboard backend is running.
    ClipboardUnavailable(String),
    /// No waiting copy with that ID (any more).
    UnknownClip(String),
    /// The request was understood and refused (see the message).
    Refused(String),
    /// Anything else.
    Failed(String),
}

impl From<DaemonError> for Error {
    fn from(e: DaemonError) -> Self {
        let m = e.to_string();
        match e {
            DaemonError::NotRunning => Error::NotRunning(m),
            DaemonError::Paused => Error::Paused(m),
            DaemonError::InvalidLink(_) => Error::InvalidLink(m),
            DaemonError::OwnLink => Error::OwnLink(m),
            DaemonError::InvalidCode => Error::InvalidCode(m),
            DaemonError::PairingLocked(_) => Error::PairingLocked(m),
            DaemonError::PairingBusy => Error::PairingBusy(m),
            DaemonError::UnknownPeer => Error::UnknownPeer(m),
            DaemonError::InvalidAddress => Error::InvalidAddress(m),
            DaemonError::InvalidArgument(_) => Error::InvalidArgument(m),
            DaemonError::InvalidSetting(_) => Error::InvalidSetting(m),
            DaemonError::Timeout => Error::Timeout(m),
            DaemonError::NoClipboard => Error::ClipboardUnavailable(m),
            DaemonError::UnknownClip => Error::UnknownClip(m),
            DaemonError::Refused(_) => Error::Refused(m),
            DaemonError::Failed(_) => Error::Failed(m),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Finds the Unix UID of a bus peer.
pub trait UidLookup: Send + Sync + 'static {
    /// The UID of the connection with unique name `sender`.
    fn uid_of<'a>(&'a self, sender: &'a str) -> BoxFuture<'a, std::result::Result<u32, String>>;
}

/// [`UidLookup`] through `org.freedesktop.DBus.GetConnectionUnixUser`.
#[derive(Debug, Clone)]
pub struct BusUidLookup {
    proxy: zbus::fdo::DBusProxy<'static>,
}

impl BusUidLookup {
    /// A lookup on `conn`'s bus.
    pub async fn new(conn: &Connection) -> zbus::Result<Self> {
        Ok(Self {
            proxy: zbus::fdo::DBusProxy::new(conn).await?,
        })
    }
}

impl UidLookup for BusUidLookup {
    fn uid_of<'a>(&'a self, sender: &'a str) -> BoxFuture<'a, std::result::Result<u32, String>> {
        Box::pin(async move {
            let name = BusName::try_from(sender).map_err(|e| e.to_string())?;
            self.proxy
                .get_connection_unix_user(name)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// The same-user check of every call. Unique names are never reused on a bus, so answers
/// are cached (bounded).
pub struct Access {
    our_uid: u32,
    lookup: Arc<dyn UidLookup>,
    cache: Mutex<HashMap<String, u32>>,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access")
            .field("our_uid", &self.our_uid)
            .finish_non_exhaustive()
    }
}

const ACCESS_CACHE: usize = 256;

impl Access {
    /// Callers must have `our_uid`.
    pub fn new(our_uid: u32, lookup: Arc<dyn UidLookup>) -> Self {
        Self {
            our_uid,
            lookup,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Our own UID (`getuid`).
    pub fn current_uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    /// Allow the call from `sender`, or `AccessDenied`. A call without a sender (no bus) and a
    /// failed lookup are denied.
    pub async fn check(&self, sender: Option<&str>) -> Result<()> {
        let Some(sender) = sender else {
            return Err(Error::AccessDenied("no sender".into()));
        };
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(sender)
            .copied();
        let uid = match cached {
            Some(u) => u,
            None => {
                let u = self.lookup.uid_of(sender).await.map_err(|e| {
                    tracing::info!(%sender, error = %e, "D-Bus caller check failed");
                    Error::AccessDenied("cannot determine the caller's user".into())
                })?;
                let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                if c.len() >= ACCESS_CACHE {
                    c.clear();
                }
                c.insert(sender.to_owned(), u);
                u
            }
        };
        if uid == self.our_uid {
            Ok(())
        } else {
            tracing::warn!(%sender, uid, "D-Bus call from another user refused");
            Err(Error::AccessDenied("the caller is not this user".into()))
        }
    }

    async fn header(&self, h: &Header<'_>) -> Result<()> {
        let s = h.sender().map(|s| s.as_str().to_owned());
        self.check(s.as_deref()).await
    }

    /// Property reads: `None` header means an internal call (change signals), allowed.
    async fn property(&self, h: Option<&Header<'_>>) -> Result<()> {
        match h {
            Some(h) => self.header(h).await,
            None => Ok(()),
        }
    }
}

/// What the daemon emits; consumed by [`run_signals`].
pub enum Signal {
    /// A peer was added or changed.
    PeerChanged(PeerDto),
    /// A peer was removed.
    PeerRemoved(DeviceId, RemovalReason),
    /// Pairing progress.
    Pairing(PairingDto),
    /// The new code of an open window, for the window's owner only.
    PairingCode {
        /// The owner's unique bus name.
        to: String,
        /// The code (secret).
        code: Zeroizing<String>,
        /// Seconds until it expires.
        expires_in: u32,
    },
    /// A device that shows a code was found, or changed.
    DeviceFound(PairingDeviceDto),
    /// It is gone (its entry's ID).
    DeviceLost(String),
    /// Core or backend state changed.
    Status {
        /// `starting`, `running`, `stopped`, `failed`.
        status: String,
        /// Detail (an error message, the address).
        detail: String,
    },
    /// An item went out or came in (no content).
    Activity {
        /// `sent` or `received`.
        direction: &'static str,
        /// The peer (empty for `sent`: every connected peer with `send`).
        peer: String,
        /// The item ID `<origin>.<counter>`.
        item: String,
    },
    /// Files on their way.
    Files(TransferDto),
    /// The list of waiting copies changed.
    Waiting,
    /// Re-read properties (all of them; clients get `PropertiesChanged`).
    Properties,
}

// Not derived: one variant has a code.
impl std::fmt::Debug for Signal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signal")
    }
}

/// The interface object.
pub struct DaemonIface {
    d: Arc<Daemon>,
    access: Arc<Access>,
}

impl std::fmt::Debug for DaemonIface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DaemonIface")
    }
}

impl DaemonIface {
    /// The interface over `d`, with `access` checking every caller.
    pub fn new(d: Arc<Daemon>, access: Arc<Access>) -> Self {
        Self { d, access }
    }
}

fn parse_id(s: &str) -> Result<DeviceId> {
    s.parse()
        .map_err(|_| Error::InvalidArgument("not a device ID".into()))
}

#[interface(name = "io.github.mrgryzon.Nibble.Daemon1")]
impl DaemonIface {
    // ----- properties -----

    /// `nibbled` version.
    #[zbus(property(emits_changed_signal = "const"))]
    async fn version(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<String> {
        self.access.property(h.as_ref()).await?;
        Ok(env!("CARGO_PKG_VERSION").to_owned())
    }

    /// This device: `DeviceId`, `Fingerprint`, `FingerprintShort`, `Name`, `Kind`.
    #[zbus(property)]
    async fn identity(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<IdentityDto> {
        self.access.property(h.as_ref()).await?;
        Ok(IdentityDto::from(&self.d.core().identity()))
    }

    /// Core status: `starting`, `running`, `stopped`, `failed`.
    #[zbus(property)]
    async fn status(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<String> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.status_name().into())
    }

    /// The UDP and TCP port the endpoint listens on (0: not listening). Open both in the firewall
    /// for inbound connections; it is the persisted per-install port unless that was busy.
    #[zbus(property)]
    async fn listening_port(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<u16> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.listening_port())
    }

    /// Where peers can reach the endpoint (`ip:port`, `[ipv6]:port`): the local interface
    /// addresses (after the interface filter) with `ListeningPort`. Empty while not listening.
    #[zbus(property)]
    async fn listening_addresses(
        &self,
        #[zbus(header)] h: Option<Header<'_>>,
    ) -> Result<Vec<String>> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.listening_addresses())
    }

    /// "Sync" is off.
    #[zbus(property)]
    async fn paused(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<bool> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.paused())
    }

    /// The clipboard backend's short name (`ext-data-control`, `wlr-data-control`, `x11`,
    /// `portal`, `fake`; empty: none).
    #[zbus(property)]
    async fn backend(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<String> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.glue_status().backend.unwrap_or_default())
    }

    /// `disabled`, `connecting`, `running`, `unavailable`; `stopped` and `denied`: the user
    /// stopped or refused the clipboard access, `RetryBackend` allows it again.
    #[zbus(property)]
    async fn backend_state(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<String> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.glue_status().state.as_str().into())
    }

    /// Why nothing is listening although the core runs ("where to sync"): empty,
    /// `waiting-for-device` or `network-not-chosen`.
    #[zbus(property)]
    async fn silent(&self, #[zbus(header)] h: Option<Header<'_>>) -> Result<String> {
        self.access.property(h.as_ref()).await?;
        Ok(self.d.silent_reason().into())
    }

    // ----- methods -----

    /// All paired devices.
    #[zbus(out_args("peers"))]
    async fn peers(&self, #[zbus(header)] h: Header<'_>) -> Result<Vec<PeerDto>> {
        self.access.header(&h).await?;
        Ok(self.d.core().peers().iter().map(PeerDto::from).collect())
    }

    /// One paired device.
    #[zbus(out_args("peer"))]
    async fn peer(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<PeerDto> {
        self.access.header(&h).await?;
        let id = parse_id(id)?;
        Ok(PeerDto::from(&self.d.peer(&id)?))
    }

    /// Open a pairing window (we are the responder) and return its link (secret: show it as a
    /// QR code, never log it) and the seconds until it expires. Replaces an open window.
    #[zbus(out_args("link", "expires_in"))]
    async fn open_pairing_window(&self, #[zbus(header)] h: Header<'_>) -> Result<(String, u32)> {
        self.access.header(&h).await?;
        let owner = h.sender().map(|s| s.as_str().to_owned());
        let (link, secs) = self.d.open_pairing_window(owner, false).await?;
        Ok((String::clone(&link), secs))
    }

    /// Open a pairing window for an 8-digit code (we are the responder) and return the code as
    /// it is shown, `1234 5678` (secret: never log it), and the seconds until it expires. While
    /// it is open, this device's name is announced on the local network. Replaces an open window.
    #[zbus(out_args("code", "expires_in"))]
    async fn open_pairing_code(&self, #[zbus(header)] h: Header<'_>) -> Result<(String, u32)> {
        self.access.header(&h).await?;
        let owner = h.sender().map(|s| s.as_str().to_owned());
        let (code, secs) = self.d.open_pairing_window(owner, true).await?;
        Ok((String::clone(&code), secs))
    }

    /// Look for devices that show a code: `PairingDeviceFound` and `PairingDeviceLost` follow.
    /// Ends after `seconds`; another call starts them again and reports what is known.
    #[zbus(out_args("seconds"))]
    async fn start_finding_devices(&self, #[zbus(header)] h: Header<'_>) -> Result<u32> {
        self.access.header(&h).await?;
        Ok(self.d.find_devices(true)?)
    }

    /// Stop looking for devices that show a code.
    async fn stop_finding_devices(&self, #[zbus(header)] h: Header<'_>) -> Result<()> {
        self.access.header(&h).await?;
        self.d.find_devices(false)?;
        Ok(())
    }

    /// Pair with the device at `addresses` (`ip:port`) that shows `code` (we are the
    /// initiator). One attempt, which uses the code up. Progress as for `PairFromLink`.
    #[zbus(out_args("handle"))]
    async fn pair_from_code(
        &self,
        #[zbus(header)] h: Header<'_>,
        addresses: Vec<String>,
        code: String,
    ) -> Result<u64> {
        self.access.header(&h).await?;
        let code = Zeroizing::new(code);
        Ok(self.d.pair_from_code(&addresses, &code)?)
    }

    /// Close the pairing window and abort a running `PairFromLink` or `PairFromCode` attempt.
    async fn cancel_pairing(&self, #[zbus(header)] h: Header<'_>) -> Result<()> {
        self.access.header(&h).await?;
        self.d.core().cancel_pairing();
        Ok(())
    }

    /// Pair using another device's link (we are the initiator). Progress arrives as
    /// `PairingUpdate` signals with `Handle` = the returned value.
    #[zbus(out_args("handle"))]
    async fn pair_from_link(&self, #[zbus(header)] h: Header<'_>, link: String) -> Result<u64> {
        self.access.header(&h).await?;
        let link = Zeroizing::new(link);
        Ok(self.d.pair_from_link(&link)?)
    }

    /// Remove a paired device (it is told if connected; `PeerRemoved` follows).
    async fn unpair(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<()> {
        self.access.header(&h).await?;
        let id = parse_id(id)?;
        Ok(self.d.unpair(&id)?)
    }

    /// Change grants: keys `Send` (s: `auto`, `manual`, `never`), `Receive` (s: `auto`, `ask`,
    /// `never`), `SendSensitive`, `ReceiveSensitive`, `Browse` (b) and `Files` (s: `save`, `ask`,
    /// `off`), any subset.
    async fn set_peer_grants(
        &self,
        #[zbus(header)] h: Header<'_>,
        id: &str,
        grants: HashMap<String, OwnedVariant>,
    ) -> Result<()> {
        self.access.header(&h).await?;
        let id = parse_id(id)?;
        let g = parse_grants(grants)?;
        Ok(self.d.set_peer_grants(&id, g)?)
    }

    /// The received copies that wait for the user (`Receive` = `ask`): no content.
    #[zbus(out_args("clips"))]
    async fn waiting_clips(&self, #[zbus(header)] h: Header<'_>) -> Result<Vec<WaitingDto>> {
        self.access.header(&h).await?;
        Ok(self.d.waiting_clips())
    }

    /// The text of a waiting copy, to show it. Private: never log it. Refused for passwords.
    #[zbus(out_args("text"))]
    async fn waiting_clip_text(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<String> {
        self.access.header(&h).await?;
        Ok(self.d.waiting_text(id)?)
    }

    /// The file of a waiting picture, to show it. Refused for passwords.
    #[zbus(out_args("data"))]
    async fn waiting_clip_image(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<Vec<u8>> {
        self.access.header(&h).await?;
        Ok(self.d.waiting_image(id)?)
    }

    /// Put a waiting copy on the clipboard.
    async fn take_clip(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<()> {
        self.access.header(&h).await?;
        Ok(self.d.take_clip(id)?)
    }

    /// Forget a waiting copy. Its sender is not told.
    async fn discard_clip(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<()> {
        self.access.header(&h).await?;
        Ok(self.d.discard_clip(id)?)
    }

    /// Send files (absolute paths, at most 128, no folders) to a paired device, now or when it is
    /// connected again within a day. Returns the transfer; `FilesChanged` tells what happens.
    #[zbus(out_args("transfer"))]
    async fn send_files(
        &self,
        #[zbus(header)] h: Header<'_>,
        peer: &str,
        paths: Vec<String>,
    ) -> Result<u64> {
        self.access.header(&h).await?;
        let peer = parse_id(peer)?;
        Ok(self.d.send_files(&peer, paths)?.0)
    }

    /// The transfers that are not over.
    #[zbus(out_args("transfers"))]
    async fn file_transfers(&self, #[zbus(header)] h: Header<'_>) -> Result<Vec<TransferDto>> {
        self.access.header(&h).await?;
        let list = self.d.core().file_transfers();
        Ok(list.iter().map(TransferDto::from).collect())
    }

    /// Accept or decline the files of a transfer that is `asking`. Another one is ignored.
    async fn answer_files(
        &self,
        #[zbus(header)] h: Header<'_>,
        transfer: u64,
        accept: bool,
    ) -> Result<()> {
        self.access.header(&h).await?;
        self.d.core().answer_files(TransferId(transfer), accept);
        Ok(())
    }

    /// Stop a transfer in either direction; files that have arrived stay. One that is over is
    /// ignored.
    async fn cancel_files(&self, #[zbus(header)] h: Header<'_>, transfer: u64) -> Result<()> {
        self.access.header(&h).await?;
        self.d.core().cancel_files(TransferId(transfer));
        Ok(())
    }

    /// Share a folder (absolute path): the devices with `Browse` may look through it and copy files
    /// from it, nothing else. Fails with a reason for the user if it cannot be shared.
    #[zbus(out_args("folder"))]
    async fn share_folder(
        &self,
        #[zbus(header)] h: Header<'_>,
        path: String,
    ) -> Result<SharedFolderDto> {
        self.access.header(&h).await?;
        let d = self.d.clone();
        let shared = tokio::task::spawn_blocking(move || d.share_folder(&path)).await;
        let shared = shared.map_err(|_| Error::Failed("the folder was not shared".into()))??;
        Ok(SharedFolderDto::from(&shared))
    }

    /// Stop sharing a folder; what a device reads from it ends at once. An unknown one is ignored.
    async fn unshare_folder(&self, #[zbus(header)] h: Header<'_>, id: u32) -> Result<()> {
        self.access.header(&h).await?;
        self.d.core().unshare_folder(id);
        Ok(())
    }

    /// The folders this device shares.
    #[zbus(out_args("folders"))]
    async fn shared_folders(&self, #[zbus(header)] h: Header<'_>) -> Result<Vec<SharedFolderDto>> {
        self.access.header(&h).await?;
        let checks: Vec<_> = self
            .d
            .core()
            .shared_folders()
            .into_iter()
            .map(|f| {
                let (d, id) = (self.d.clone(), f.id);
                let check = tokio::task::spawn_blocking(move || d.core().folder_available(id));
                (f, check)
            })
            .collect();
        // A disk that hangs must not keep the list from the user.
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut list = Vec::new();
        for (f, check) in checks {
            let available = matches!(tokio::time::timeout_at(end, check).await, Ok(Ok(true)));
            list.push(SharedFolderDto {
                available,
                ..SharedFolderDto::from(&f)
            });
        }
        Ok(list)
    }

    /// Look into the shared folders of a device: `folder` 0 and no `path` for the list of them, else
    /// an ID from that list and the names below it. The answer can take a minute.
    #[zbus(out_args("listing"))]
    async fn browse(
        &self,
        #[zbus(header)] h: Header<'_>,
        peer: &str,
        folder: u32,
        path: Vec<String>,
    ) -> Result<ListingDto> {
        self.access.header(&h).await?;
        let peer = parse_id(peer)?;
        Ok(self.d.browse(&peer, folder, path).await?.into())
    }

    /// Copy files (names and sizes from `Browse`, at most 128) from that folder of a device into
    /// `FileFolder`. Returns the transfer; `FilesChanged` tells what happens.
    #[zbus(out_args("transfer"))]
    async fn copy_files(
        &self,
        #[zbus(header)] h: Header<'_>,
        peer: &str,
        folder: u32,
        path: Vec<String>,
        files: Vec<(String, u64)>,
    ) -> Result<u64> {
        self.access.header(&h).await?;
        let peer = parse_id(peer)?;
        self.d.check_on()?;
        let core = self.d.core();
        let id = core.copy_files(&peer, folder, path, files);
        Ok(id.map_err(DaemonError::from)?.0)
    }

    /// The settings (see docs/desktop/dbus-api.md).
    #[zbus(out_args("settings"))]
    async fn get_settings(&self, #[zbus(header)] h: Header<'_>) -> Result<SettingsDto> {
        self.access.header(&h).await?;
        Ok(self.d.settings())
    }

    /// Change settings: any subset of the `GetSettings` keys. All or nothing.
    async fn set_settings(
        &self,
        #[zbus(header)] h: Header<'_>,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
        changes: HashMap<String, OwnedVariant>,
    ) -> Result<()> {
        self.access.header(&h).await?;
        let c = SettingsChange::parse(changes)?;
        self.d.set_settings(c)?;
        self.identity_changed(&e).await?;
        self.paused_changed(&e).await?;
        // Turned on where it stays silent, the core reports nothing new.
        self.silent_changed(&e).await?;
        Ok(())
    }

    /// The networks this computer is on and the chosen ones (names are private). Asks the
    /// kernel each time.
    #[zbus(out_args("networks"))]
    async fn networks(&self, #[zbus(header)] h: Header<'_>) -> Result<Vec<NetworkDto>> {
        self.access.header(&h).await?;
        Ok(self.d.networks().into_iter().map(Into::into).collect())
    }

    /// Add a network this computer is on (`Id` of `Networks`) to the chosen ones.
    async fn add_network(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<()> {
        self.access.header(&h).await?;
        Ok(self.d.add_network(id)?)
    }

    /// Take a network off the chosen ones.
    async fn remove_network(&self, #[zbus(header)] h: Header<'_>, id: &str) -> Result<()> {
        self.access.header(&h).await?;
        Ok(self.d.remove_network(id)?)
    }

    /// Diagnostics (no content).
    #[zbus(out_args("diagnostics"))]
    async fn diagnostics(&self, #[zbus(header)] h: Header<'_>) -> Result<DiagnosticsDto> {
        self.access.header(&h).await?;
        Ok(self.d.diagnostics())
    }

    /// Read the current clipboard and send it (even if it was there before the daemon
    /// started). Refused for password-manager items (unless synced) and received items.
    async fn send_clipboard_now(&self, #[zbus(header)] h: Header<'_>) -> Result<()> {
        self.access.header(&h).await?;
        Ok(self.d.send_clipboard_now().await?)
    }

    /// Connect the clipboard backend again now (for example after the portal consent was
    /// denied or sharing was stopped: the daemon does not try again by itself).
    async fn retry_backend(&self, #[zbus(header)] h: Header<'_>) -> Result<()> {
        self.access.header(&h).await?;
        self.d.retry_backend();
        Ok(())
    }

    /// Turn "Sync" off or on (persisted).
    async fn set_paused(
        &self,
        #[zbus(header)] h: Header<'_>,
        #[zbus(signal_emitter)] e: SignalEmitter<'_>,
        paused: bool,
    ) -> Result<()> {
        self.access.header(&h).await?;
        self.d.set_paused(paused)?;
        self.paused_changed(&e).await?;
        self.silent_changed(&e).await?;
        Ok(())
    }

    /// Add an address (`ip:port`, `[ipv6]:port`, `host:port`) for a peer (`peer` = device ID)
    /// or for any peer (`peer` empty).
    async fn add_manual_address(
        &self,
        #[zbus(header)] h: Header<'_>,
        peer: &str,
        address: &str,
    ) -> Result<()> {
        self.access.header(&h).await?;
        let peer = if peer.is_empty() {
            None
        } else {
            Some(parse_id(peer)?)
        };
        Ok(self
            .d
            .core()
            .add_manual_address(peer, address)
            .map_err(DaemonError::from)?)
    }

    // ----- signals -----

    /// A peer was added or changed (name, grants, state).
    #[zbus(signal)]
    async fn peer_changed(e: &SignalEmitter<'_>, peer: PeerDto) -> zbus::Result<()>;

    /// A peer was removed; `reason` is `local` or `by-peer`.
    #[zbus(signal)]
    async fn peer_removed(e: &SignalEmitter<'_>, id: &str, reason: &str) -> zbus::Result<()>;

    /// Pairing progress (never the link or code).
    #[zbus(signal)]
    async fn pairing_update(e: &SignalEmitter<'_>, update: PairingDto) -> zbus::Result<()>;

    /// The code after a wrong attempt used up the last one, unicast to the caller of
    /// `OpenPairingCode` only.
    #[zbus(signal)]
    async fn pairing_code(e: &SignalEmitter<'_>, code: &str, expires_in: u32) -> zbus::Result<()>;

    /// A device that shows a code was found, or changed. Untrusted: any device on the network
    /// can use any name.
    #[zbus(signal)]
    async fn pairing_device_found(
        e: &SignalEmitter<'_>,
        device: PairingDeviceDto,
    ) -> zbus::Result<()>;

    /// A found device is gone.
    #[zbus(signal)]
    async fn pairing_device_lost(e: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;

    /// Files were offered, moved on (a few times per second) or are over (`State` = `ended`: the
    /// last signal of a transfer).
    #[zbus(signal)]
    async fn files_changed(e: &SignalEmitter<'_>, transfer: TransferDto) -> zbus::Result<()>;

    /// The list of `WaitingClips` changed. No content, no IDs: ask for the list.
    #[zbus(signal)]
    async fn waiting_clips_changed(e: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Core status changed (`starting`, `running`, `stopped`, `failed`) with a detail.
    #[zbus(signal, name = "StatusChanged")]
    async fn status_signal(e: &SignalEmitter<'_>, status: &str, detail: &str) -> zbus::Result<()>;

    /// An item was sent or received: `direction` (`sent`, `received`), `peer` (device ID;
    /// empty for `sent`), `item` (`<origin>.<counter>`). Never content or size.
    #[zbus(signal)]
    async fn clipboard_activity(
        e: &SignalEmitter<'_>,
        direction: &str,
        peer: &str,
        item: &str,
    ) -> zbus::Result<()>;
}

/// Emit `signals` on `conn` until the channel closes.
pub async fn run_signals(conn: Connection, mut signals: mpsc::UnboundedReceiver<Signal>) {
    let Ok(iface) = conn
        .object_server()
        .interface::<_, DaemonIface>(OBJECT_PATH)
        .await
    else {
        tracing::error!("the D-Bus interface is not registered; no signals");
        return;
    };
    while let Some(s) = signals.recv().await {
        let e = iface.signal_emitter();
        let r = match s {
            Signal::PeerChanged(p) => DaemonIface::peer_changed(e, p).await,
            Signal::PeerRemoved(id, why) => {
                DaemonIface::peer_removed(e, &id.to_string(), removal_name(why)).await
            }
            Signal::Pairing(p) => DaemonIface::pairing_update(e, p).await,
            Signal::DeviceFound(d) => DaemonIface::pairing_device_found(e, d).await,
            Signal::Files(t) => DaemonIface::files_changed(e, t).await,
            Signal::Waiting => DaemonIface::waiting_clips_changed(e).await,
            Signal::DeviceLost(id) => DaemonIface::pairing_device_lost(e, &id).await,
            Signal::PairingCode {
                to,
                code,
                expires_in,
            } => match BusName::try_from(to.as_str()) {
                Ok(dest) => {
                    let e = e.clone().set_destination(dest);
                    DaemonIface::pairing_code(&e, &code, expires_in).await
                }
                Err(err) => Err(err),
            },
            Signal::Status { status, detail } => {
                let r = DaemonIface::status_signal(e, &status, &detail).await;
                let i = iface.get().await;
                let _ = i.status_changed(e).await;
                let _ = i.listening_port_changed(e).await;
                let _ = i.listening_addresses_changed(e).await;
                let _ = i.backend_changed(e).await;
                let _ = i.backend_state_changed(e).await;
                let _ = i.paused_changed(e).await;
                let _ = i.silent_changed(e).await;
                r
            }
            Signal::Activity {
                direction,
                peer,
                item,
            } => DaemonIface::clipboard_activity(e, direction, &peer, &item).await,
            Signal::Properties => {
                let i = iface.get().await;
                let _ = i.identity_changed(e).await;
                let _ = i.status_changed(e).await;
                let _ = i.backend_changed(e).await;
                let _ = i.backend_state_changed(e).await;
                let _ = i.listening_addresses_changed(e).await;
                let _ = i.listening_port_changed(e).await;
                let _ = i.silent_changed(e).await;
                i.paused_changed(e).await
            }
        };
        if let Err(err) = r {
            tracing::debug!(error = %err, "could not emit a D-Bus signal");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(
        std::result::Result<u32, String>,
        std::sync::atomic::AtomicU32,
    );

    impl UidLookup for Fixed {
        fn uid_of<'a>(
            &'a self,
            _sender: &'a str,
        ) -> BoxFuture<'a, std::result::Result<u32, String>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = self.0.clone();
            Box::pin(async move { r })
        }
    }

    #[tokio::test]
    async fn same_uid_only() {
        let me = Access::current_uid();
        let ok = Arc::new(Fixed(Ok(me), Default::default()));
        let a = Access::new(me, ok.clone());
        assert!(a.check(Some(":1.5")).await.is_ok());
        assert!(a.check(Some(":1.5")).await.is_ok());
        assert_eq!(ok.1.load(std::sync::atomic::Ordering::Relaxed), 1, "cached");
        assert!(matches!(a.check(None).await, Err(Error::AccessDenied(_))));

        let other = Access::new(me, Arc::new(Fixed(Ok(me + 1), Default::default())));
        assert!(matches!(
            other.check(Some(":1.6")).await,
            Err(Error::AccessDenied(_))
        ));
        let failing = Access::new(me, Arc::new(Fixed(Err("gone".into()), Default::default())));
        assert!(matches!(
            failing.check(Some(":1.7")).await,
            Err(Error::AccessDenied(_))
        ));
        // Internal property reads (no header) are allowed.
        assert!(failing.property(None).await.is_ok());
    }
}

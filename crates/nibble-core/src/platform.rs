// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform traits: [`SecretStore`] (with the 0600 [`FileSecretStore`]),
//! [`CoreListener`] (the one event callback interface) and [`PlatformHooks`] (socket binding and
//! platform-driven discovery, no-ops by default).
//!
//! They are shaped for UniFFI `with_foreign` traits: owned or borrowed strings and bytes,
//! no generics, no async. The Linux Secret Service store (oo7) lives in `nibble-platform-linux`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use zeroize::Zeroizing;

use crate::api::{
    ClearClip, CoreStatus, DiagnosticEvent, LogLevel, PairingUpdate, PeerInfo, RemoteClip,
    RemovalReason, WaitingClip,
};
use crate::files::{FileEvent, FileFailure, FileStorage, TransferId};
use crate::fsutil::{self, ReadError};
use crate::share::{BrowseError, BrowseId, FolderSharing, Listing};
pub use nibble_crypto::DeviceId;
pub use nibble_discovery::AdvertisedInstance;
use nibble_discovery::PairingAdvertisement;

/// Largest secret the file store reads.
const MAX_SECRET_BYTES: u64 = 64 << 10;

/// A secret store failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    /// The stored secret is readable by group or others (01 §1.6: refuse to load it). Fix the
    /// mode (`chmod 600`) after checking that nobody else could have read it.
    #[error("secret {key:?} has a mode wider than 0600; refusing to load it")]
    InsecurePermissions {
        /// The key.
        key: String,
    },
    /// The key is not a valid name (`[a-z0-9._-]`, 1–64 characters, not starting with `.`).
    #[error("invalid secret name")]
    InvalidKey,
    /// The stored value is not a regular file, or is too large.
    #[error("secret {key:?} is not a regular file of a sane size")]
    Corrupt {
        /// The key.
        key: String,
    },
    /// The backend is unavailable or failed (I/O, keyring locked, Keystore error).
    #[error("secret store: {0}")]
    Backend(String),
}

/// Where secrets live (01 §1.6): the identity seed, our `disc_key`s and every peer's `disc_key`.
/// Keys are short ASCII names (see [`SecretError::InvalidKey`]); values are small byte strings.
/// Implementations must be safe to call from any thread. Android wraps values with a Keystore
/// key, Linux uses the Secret Service with this file store as fallback.
pub trait SecretStore: Send + Sync {
    /// The value stored under `key`, `None` if there is none.
    fn load(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError>;
    /// Store `value` under `key`, replacing any previous value. Must be durable on return.
    fn store(&self, key: &str, value: &[u8]) -> Result<(), SecretError>;
    /// Delete `key`; deleting a missing key is not an error.
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key.starts_with('.')
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// One file per secret in a private directory (0700), each file mode 0600, written atomically.
/// Loading refuses a file whose mode grants anything to group or others (01 §1.6), and
/// symlinks. Integrity and confidentiality rest on the user account, the same as for the peer
/// store next to it.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    dir: PathBuf,
}

impl FileSecretStore {
    /// A store in `dir` (created with mode 0700 if missing; an existing directory is set to
    /// 0700). The directory must be dedicated to this store.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, SecretError> {
        let dir = dir.into();
        fsutil::ensure_private_dir(&dir).map_err(|e| SecretError::Backend(e.to_string()))?;
        Ok(Self { dir })
    }

    /// The store the core uses by default: `<data_dir>/secrets`.
    pub fn in_data_dir(data_dir: &Path) -> Result<Self, SecretError> {
        Self::new(data_dir.join("secrets"))
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, key: &str) -> Result<PathBuf, SecretError> {
        if valid_key(key) {
            Ok(self.dir.join(key))
        } else {
            Err(SecretError::InvalidKey)
        }
    }
}

impl SecretStore for FileSecretStore {
    fn load(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
        let path = self.path(key)?;
        match fsutil::read_private(&path, MAX_SECRET_BYTES) {
            Ok(v) => Ok(v.map(Zeroizing::new)),
            Err(ReadError::Permissions) => {
                Err(SecretError::InsecurePermissions { key: key.into() })
            }
            Err(ReadError::NotAFile | ReadError::TooLarge) => {
                Err(SecretError::Corrupt { key: key.into() })
            }
            Err(ReadError::Io(e)) => Err(SecretError::Backend(e.to_string())),
        }
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        let path = self.path(key)?;
        fsutil::atomic_write(&path, value).map_err(|e| SecretError::Backend(e.to_string()))
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        let path = self.path(key)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SecretError::Backend(e.to_string())),
        }
    }
}

/// What waits ([`Notification::ClipWaiting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingKind {
    /// Text.
    Text,
    /// A picture.
    Picture,
    /// A password or similar: its content is never shown.
    Password,
}

/// The start of a text from another device. `Debug` does not show it.
#[derive(Clone, PartialEq, Eq)]
pub struct Preview(pub String);

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Preview(<redacted>)")
    }
}

/// A user-visible event the daemon raises through a [`Notifier`].
///
/// A notification says which peer did what (ADR 0011 #5). The one exception is
/// [`Notification::ClipWaiting`], whose [`Preview`] holds the start of a text that the user has to
/// decide about, unless they turned that off. Names of peers and files, and that preview, come from
/// the remote device and are untrusted text; a [`Notifier`] must treat them as plain text (strip
/// control characters, escape markup, truncate).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Notification {
    /// A clip from `peer_name` was applied to the local clipboard.
    ClipReceived {
        /// The sending peer's name.
        peer_name: String,
    },
    /// A copy from `peer_name` waits until the user takes or discards it
    /// ([`crate::RecvMode::Ask`]).
    ClipWaiting {
        /// The sending peer's name.
        peer_name: String,
        /// What it is.
        kind: WaitingKind,
        /// Its size in bytes.
        size: u64,
        /// The start of the text; `None` for pictures and passwords, and when the user hides it.
        preview: Option<Preview>,
    },
    /// The user pressed "Copy" or "Discard" and nothing could be done.
    ClipNotTaken {
        /// The item is not there any more; else the clipboard is not available.
        gone: bool,
    },
    /// `peer_name` wants to pair with us (a pairing window is open).
    PairingRequest {
        /// The requesting device's name.
        peer_name: String,
    },
    /// Pairing with `peer_name` succeeded.
    PairingSucceeded {
        /// The new peer's name.
        peer_name: String,
    },
    /// A pairing attempt failed or was rejected; the peer name is known only after the
    /// handshake got far enough.
    PairingFailed {
        /// The other device's name, if known.
        peer_name: Option<String>,
    },
    /// The portal clipboard session needs the user's consent again (GNOME, 03 §3.4).
    PortalReconsentNeeded,
    /// The user stopped or refused the clipboard access; nothing is synced until they allow it
    /// again (GNOME).
    ClipboardStopped,
    /// A clipboard backend is unavailable or stopped working.
    BackendUnavailable {
        /// A short backend name such as `wlr-data-control` or `portal` (not user data).
        backend: String,
    },
    /// The device identity was used before but cannot be loaded now (for example the Secret
    /// Service that held it is locked or gone), so the daemon refuses to start rather than
    /// silently become a new device (the identity-loss guard).
    IdentityUnavailable,
    /// `peer_name` wants to send files; answer with [`crate::Core::answer_files`].
    FilesAsked {
        /// The transfer.
        id: TransferId,
        /// The sending peer's name.
        peer_name: String,
        /// The names of the files.
        names: Vec<String>,
        /// The size of all of them.
        total_bytes: u64,
    },
    /// Files from `peer_name` were stored.
    FilesReceived {
        /// The transfer.
        id: TransferId,
        /// The sending peer's name.
        peer_name: String,
        /// The names they were stored under.
        names: Vec<String>,
        /// How many others were not.
        failed: usize,
    },
    /// No file of `peer_name` was stored, for a reason on this side.
    FilesNotSaved {
        /// The transfer.
        id: TransferId,
        /// The sending peer's name.
        peer_name: String,
        /// Why.
        reason: FileFailure,
    },
    /// The user asked to see a folder and no application showed it.
    FolderNotOpened {
        /// Its path: this device's own setting, nothing from a peer.
        folder: String,
    },
}

/// Buttons of a notification.
pub struct Buttons {
    /// Their texts.
    pub labels: &'static [&'static str],
    /// Called with the number of the one that was pressed, at most once.
    pub pressed: Box<dyn FnOnce(usize) + Send>,
    /// Called when the notification itself is clicked, not one of the buttons.
    pub clicked: Option<Box<dyn FnOnce() + Send>>,
    /// Take the notification off the screen when the other end sends or is dropped; `None`: it stays.
    pub withdraw: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl std::fmt::Debug for Buttons {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Buttons")
            .field("labels", &self.labels)
            .finish_non_exhaustive()
    }
}

/// Shows [`Notification`]s to the user (desktop notifications on Linux). Implementations must
/// return at once (queue or drop; never block the caller on D-Bus) and be callable from any
/// thread.
pub trait Notifier: Send + Sync {
    /// Show (or rate-limit away) one notification.
    fn notify(&self, n: Notification);
    /// The same with buttons. Without support for them it is shown without.
    fn notify_with(&self, n: Notification, buttons: Buttons) {
        let _ = buttons;
        self.notify(n);
    }
}

/// A [`Notifier`] that shows nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn notify(&self, n: Notification) {
        let _ = n;
    }
}

/// The single event interface of the core. Every method is called from one
/// dedicated thread (`nibble-events`), in order, never from a tokio worker and never while the
/// core holds a lock, so an implementation may call back into [`crate::Core`]. A panic in a
/// callback loses only that event. Nothing passed here contains secrets; only
/// [`CoreListener::on_remote_clip`] carries clipboard content, and only
/// [`PairingUpdate::WindowOpened`] and [`PairingUpdate::Code`] carry the (secret) pairing URI or code.
///
/// Implementations should return quickly: events queue behind a slow callback.
pub trait CoreListener: Send + Sync {
    /// A remote item was applied: write it to the local clipboard (with the receiver flags of
    /// 05 §5.9). The engine already acknowledged it (`APPLIED`) when this is called, so a
    /// failed write is not reported back to the origin (decision: no `ack_remote_clip`).
    fn on_remote_clip(&self, clip: RemoteClip);
    /// The TTL of a received (usually sensitive) item elapsed: clear the clipboard **only if**
    /// it still holds this item ([`ClearClip::matches`]), 05 §5.8.
    fn on_clear_clip(&self, clear: ClearClip) {
        let _ = clear;
    }
    /// The items that wait for the user changed ([`crate::RecvMode::Ask`]): this is the whole
    /// list now, the oldest first. Answer with [`crate::Core::take_clip`] or
    /// [`crate::Core::discard_clip`].
    fn on_waiting_clips(&self, clips: Vec<WaitingClip>) {
        let _ = clips;
    }
    /// A peer was added, changed (name, grants) or changed state (connected, offline,
    /// confirmed).
    fn on_peer_state(&self, peer: PeerInfo) {
        let _ = peer;
    }
    /// A peer was removed: by the user here, or because it removed this device (02 §2.5).
    fn on_peer_removed(&self, peer: DeviceId, reason: RemovalReason) {
        let _ = (peer, reason);
    }
    /// Pairing progress and results of both roles.
    fn on_pairing(&self, update: PairingUpdate) {
        let _ = update;
    }
    /// Files on their way, in both directions ([`crate::Core::send_files`]). Names in it come from
    /// the peer: show them as plain text and never log them.
    fn on_files(&self, event: FileEvent) {
        let _ = event;
    }
    /// The answer to [`crate::Core::browse`]. Names in it come from the peer: show them as plain text
    /// and never log them.
    fn on_browsed(&self, id: BrowseId, result: Result<Listing, BrowseError>) {
        let _ = (id, result);
    }
    /// The core started, failed to start, or stopped.
    fn on_status(&self, status: CoreStatus) {
        let _ = status;
    }
    /// A log line of the core (device IDs, item IDs, sizes and codes only, 07 §7.6), at or
    /// above `CoreConfig::listener_log_level`. The same line goes to `tracing`.
    fn on_log(&self, level: LogLevel, message: String) {
        let _ = (level, message);
    }
    /// A diagnostic event (sync decisions, pin failures, sessions, storage problems).
    fn on_diagnostic(&self, event: DiagnosticEvent) {
        let _ = event;
    }
}

/// Platform hooks, all optional with no-op defaults.
///
/// - [`PlatformHooks::bind_socket`] runs synchronously on a core thread while a socket (UDP, the TCP
///   listener, each outgoing TCP connection) is being created (before `bind`), e.g. Android `Network.bindSocket(fd)`. It must not call
///   back into the core.
/// - The discovery hooks are used with [`crate::DiscoveryMode::External`]: the platform runs
///   the mDNS responder and browser (Android `NsdManager`) and reports what it sees with
///   [`crate::Core::on_discovery`]. They are called from the event thread, like the listener.
pub trait PlatformHooks: Send + Sync {
    /// Where files from other devices are stored; asked for once, by [`crate::Core::new`]. `None`
    /// (the default): sending files is not offered to any device, in either direction.
    fn file_storage(&self) -> Option<Arc<dyn FileStorage>> {
        None
    }
    /// How folders are shared (11 §11.8); asked for once, by [`crate::Core::new`]. `own` is a folder
    /// that must never be shared: the data directory. `None` (the default): this device shares nothing.
    fn folder_sharing(&self, own: &Path) -> Option<Arc<dyn FolderSharing>> {
        let _ = own;
        None
    }
    /// True if [`PlatformHooks::bind_socket`] must run on every new socket.
    fn wants_bind_socket(&self) -> bool {
        false
    }
    /// Prepare the fresh, unbound socket `fd`. Returning false aborts the bind (the core reports
    /// `CoreStatus::StartFailed`) or the outgoing TCP connection; there is no fallback to an unprepared socket.
    fn bind_socket(&self, fd: i32) -> bool {
        let _ = fd;
        true
    }
    /// Register `instance` with the platform's mDNS responder (replacing any previous one), or
    /// withdraw it with `None`.
    fn set_discovery_advertisement(&self, instance: Option<AdvertisedInstance>) {
        let _ = instance;
    }
    /// Start or stop browsing for `_nibble._udp`.
    fn set_discovery_browsing(&self, on: bool) {
        let _ = on;
    }
    /// Register this on `_nibble-pair._udp` (06 §6.7) while the user shows a code, or withdraw
    /// it with `None`. Without it, the other device's user has to type our address.
    fn set_pairing_advertisement(&self, adv: Option<PairingAdvertisement>) {
        let _ = adv;
    }
    /// Start or stop browsing for `_nibble-pair._udp`; report with
    /// [`crate::PlatformDiscoveryEvent::PairingResolved`] and `PairingLost`.
    fn set_pairing_browsing(&self, on: bool) {
        let _ = on;
    }
    /// The interface addresses that count as this device's local networks (03 §3.1), or
    /// `None` (the default) for every interface of the OS.
    ///
    /// The core uses the answer everywhere it would otherwise read the OS list: the on-link
    /// prefixes of the receive filter and of dialing (transport), the address cache's scope,
    /// the addresses put into pairing links, and the check of manual addresses. The Linux
    /// daemon leaves out container bridges, VPNs and down interfaces here
    /// (`nibble_platform_linux::filter_interfaces`). Loopback in the list is ignored for
    /// advertising, as without the hook.
    ///
    /// Called from core threads (the actor, the transport's housekeeping, and the caller of
    /// [`crate::Core::add_manual_address`]) on start, settings and network changes and about
    /// every few seconds; it must return quickly and must not call back into the core.
    fn local_interfaces(&self) -> Option<Vec<LocalInterface>> {
        None
    }
    /// The interfaces (names from [`PlatformHooks::local_interfaces`]) that are on a network
    /// the user chose to sync on, when another listed one is not; `None` (the default): no
    /// restriction. While restricted, only peers on those interfaces' on-link prefixes (and
    /// the extra local prefixes) are dialed or heard, and discovery runs on them only; an
    /// empty list means silent. A pairing in progress lifts the restriction; while the user looks
    /// for devices that show a code, only that search runs on every interface. Called like
    /// `local_interfaces`; after a change send [`crate::Core::on_network`] or
    /// [`crate::Core::set_listen_policy`].
    fn chosen_interfaces(&self) -> Option<Vec<String>> {
        None
    }
}

/// One local interface address for [`PlatformHooks::local_interfaces`]. A plain record, shaped
/// for UniFFI (`nibble-ffi` passes `ip` as a string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInterface {
    /// The interface name (`wlan0`), for diagnostics only.
    pub name: String,
    /// The address.
    pub ip: std::net::IpAddr,
    /// The prefix length of its on-link network (`/32` and `/128` say nothing about the link).
    pub prefix_len: u8,
}

/// [`PlatformHooks`] that do nothing (Linux desktop, CLI, tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl PlatformHooks for NoHooks {
    fn file_storage(&self) -> Option<Arc<dyn FileStorage>> {
        local_files()
    }
    fn folder_sharing(&self, own: &Path) -> Option<Arc<dyn FolderSharing>> {
        #[cfg(target_os = "linux")]
        return Some(Arc::new(crate::LocalShares::new([own.to_owned()])));
        #[cfg(not(target_os = "linux"))]
        {
            let _ = own;
            None
        }
    }
}

/// [`crate::LocalFiles`] on Linux, nothing elsewhere.
fn local_files() -> Option<Arc<dyn FileStorage>> {
    #[cfg(target_os = "linux")]
    return Some(Arc::new(crate::files::LocalFiles::new()));
    #[cfg(not(target_os = "linux"))]
    None
}

impl fmt::Debug for dyn CoreListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CoreListener")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_store_round_trip_and_mode() {
        let d = tempfile::tempdir().unwrap();
        let s = FileSecretStore::new(d.path().join("secrets")).unwrap();
        assert_eq!(s.load("identity").unwrap(), None);
        s.store("identity", b"seed").unwrap();
        assert_eq!(s.load("identity").unwrap().unwrap().as_slice(), b"seed");
        s.store("identity", b"other").unwrap();
        assert_eq!(s.load("identity").unwrap().unwrap().as_slice(), b"other");
        s.delete("identity").unwrap();
        s.delete("identity").unwrap();
        assert_eq!(s.load("identity").unwrap(), None);
        for bad in ["", ".x", "a/b", "../x", "A", &"x".repeat(65)] {
            assert_eq!(s.load(bad), Err(SecretError::InvalidKey), "{bad:?}");
            assert_eq!(s.store(bad, b"v"), Err(SecretError::InvalidKey));
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_store_refuses_wide_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let s = FileSecretStore::new(d.path()).unwrap();
        s.store("identity", b"seed").unwrap();
        let p = d.path().join("identity");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for mode in [0o644, 0o640, 0o604, 0o660] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                s.load("identity"),
                Err(SecretError::InsecurePermissions {
                    key: "identity".into()
                }),
                "{mode:o}"
            );
        }
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(s.load("identity").unwrap().is_some());
        // A symlink to a secret is refused.
        std::os::unix::fs::symlink(&p, d.path().join("link")).unwrap();
        assert_eq!(
            s.load("link"),
            Err(SecretError::Corrupt { key: "link".into() })
        );
    }
}

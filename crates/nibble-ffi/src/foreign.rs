// SPDX-License-Identifier: GPL-3.0-or-later
//! The callback interfaces the app implements, and their adapters to the core's traits. A
//! failing callback fails closed and never takes a core thread with it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nibble_core as core;
use zeroize::Zeroizing;

use crate::files::Storage;
use crate::share::Folders;
use crate::{
    AdvertisedInstance, BrowseResult, CallbackError, ClearClip, CoreStatus, DiagnosticEvent,
    FileEvent, FileStorage, FolderSharing, LocalInterface, LogLevel, PairingAdvertisement,
    PairingUpdate, PeerInfo, RemoteClip, RemovalReason, WaitingClip,
};

/// Where secrets live (on Android: wrapped by a Keystore key). Must be callable from any thread.
#[uniffi::export(with_foreign)]
pub trait SecretStore: Send + Sync {
    /// The value under `key`, `None` if there is none.
    fn load(&self, key: String) -> Result<Option<Vec<u8>>, CallbackError>;
    /// Replace the value under `key`; durable on return.
    fn store(&self, key: String, value: Vec<u8>) -> Result<(), CallbackError>;
    /// Deleting a missing key is not an error.
    fn delete(&self, key: String) -> Result<(), CallbackError>;
}

/// See `nibble_core::PlatformHooks`. No method may call back into the core.
#[uniffi::export(with_foreign)]
pub trait PlatformHooks: Send + Sync {
    fn wants_bind_socket(&self) -> Result<bool, CallbackError>;
    /// Prepare the unbound UDP socket `fd`; false aborts the start.
    fn bind_socket(&self, fd: i32) -> Result<bool, CallbackError>;
    /// Register with `NsdManager`, or withdraw with `None`.
    fn set_discovery_advertisement(
        &self,
        instance: Option<AdvertisedInstance>,
    ) -> Result<(), CallbackError>;
    /// Start or stop browsing for `_nibble._udp`.
    fn set_discovery_browsing(&self, on: bool) -> Result<(), CallbackError>;
    /// Register on `_nibble-pair._udp`, or withdraw with `None`.
    fn set_pairing_advertisement(
        &self,
        advertisement: Option<PairingAdvertisement>,
    ) -> Result<(), CallbackError>;
    /// Start or stop browsing for `_nibble-pair._udp`.
    fn set_pairing_browsing(&self, on: bool) -> Result<(), CallbackError>;
    /// The addresses of the local networks, or `None` for every interface. Must return quickly.
    fn local_interfaces(&self) -> Result<Option<Vec<LocalInterface>>, CallbackError>;
}

/// Events of the core, from one thread, in order. Return quickly. Implementations must be
/// thread-safe: the warning about a failing `local_interfaces` comes from the thread that asked.
#[uniffi::export(with_foreign)]
pub trait CoreListener: Send + Sync {
    fn on_status(&self, status: CoreStatus) -> Result<(), CallbackError>;
    /// Write it to the clipboard.
    fn on_remote_clip(&self, clip: RemoteClip) -> Result<(), CallbackError>;
    fn on_clear_clip(&self, clear: Arc<ClearClip>) -> Result<(), CallbackError>;
    /// The items that wait for the user, all of them, each time the list changes.
    fn on_waiting_clips(&self, clips: Vec<WaitingClip>) -> Result<(), CallbackError>;
    fn on_peer_state(&self, peer: PeerInfo) -> Result<(), CallbackError>;
    fn on_peer_removed(
        &self,
        device_id: String,
        reason: RemovalReason,
    ) -> Result<(), CallbackError>;
    fn on_pairing(&self, update: PairingUpdate) -> Result<(), CallbackError>;
    /// Device IDs, item IDs, sizes, codes and addresses only.
    fn on_log(&self, level: LogLevel, message: String) -> Result<(), CallbackError>;
    fn on_diagnostic(&self, event: DiagnosticEvent) -> Result<(), CallbackError>;
    /// Files on their way (11). Names are **untrusted** and private: never log them.
    fn on_files(&self, event: FileEvent) -> Result<(), CallbackError>;
    /// The answer to `browse`. Names are **untrusted** and private: never log them.
    fn on_browsed(&self, id: u64, result: BrowseResult) -> Result<(), CallbackError>;
}

/// Calls a callback; a panic (a broken reply from the app's side) is a failure like any other.
fn guard<T>(call: impl FnOnce() -> Result<T, CallbackError>) -> Result<T, CallbackError> {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or(Err(CallbackError::Failed))
}

/// The exception's text is not passed on: it could hold the secret.
fn backend() -> core::SecretError {
    core::SecretError::Backend("the platform secret store failed".into())
}

pub(crate) struct Secrets(pub Arc<dyn SecretStore>);

impl core::SecretStore for Secrets {
    fn load(&self, key: &str) -> Result<Option<Zeroizing<Vec<u8>>>, core::SecretError> {
        match guard(|| self.0.load(key.to_owned())) {
            Ok(v) => Ok(v.map(Zeroizing::new)),
            Err(_) => Err(backend()),
        }
    }

    fn store(&self, key: &str, value: &[u8]) -> Result<(), core::SecretError> {
        guard(|| self.0.store(key.to_owned(), value.to_vec())).map_err(|_| backend())
    }

    fn delete(&self, key: &str) -> Result<(), core::SecretError> {
        guard(|| self.0.delete(key.to_owned())).map_err(|_| backend())
    }
}

pub(crate) struct Hooks {
    hooks: Arc<dyn PlatformHooks>,
    listener: Arc<dyn CoreListener>,
    files: Option<Arc<dyn FileStorage>>,
    folders: Option<Arc<dyn FolderSharing>>,
    /// `local_interfaces` is failing and the warning was sent.
    warned: AtomicBool,
}

impl Hooks {
    pub(crate) fn new(
        hooks: Arc<dyn PlatformHooks>,
        listener: Arc<dyn CoreListener>,
        files: Option<Arc<dyn FileStorage>>,
        folders: Option<Arc<dyn FolderSharing>>,
    ) -> Self {
        Self {
            hooks,
            listener,
            files,
            folders,
            warned: AtomicBool::new(false),
        }
    }
}

impl core::PlatformHooks for Hooks {
    fn file_storage(&self) -> Option<Arc<dyn core::FileStorage>> {
        let storage = self.files.clone()?;
        Some(Arc::new(Storage(storage)))
    }

    // The data directory is private to the app: no folder the user can pick reaches it.
    fn folder_sharing(&self, _own: &Path) -> Option<Arc<dyn core::FolderSharing>> {
        let folders = self.folders.clone()?;
        Some(Arc::new(Folders(folders)))
    }

    fn wants_bind_socket(&self) -> bool {
        // On failure, ask: `bind_socket` then fails closed.
        guard(|| self.hooks.wants_bind_socket()).unwrap_or(true)
    }

    fn bind_socket(&self, fd: i32) -> bool {
        guard(|| self.hooks.bind_socket(fd)).unwrap_or(false)
    }

    fn set_discovery_advertisement(&self, instance: Option<core::AdvertisedInstance>) {
        let _ = guard(|| {
            self.hooks
                .set_discovery_advertisement(instance.map(Into::into))
        });
    }

    fn set_discovery_browsing(&self, on: bool) {
        let _ = guard(|| self.hooks.set_discovery_browsing(on));
    }

    fn set_pairing_advertisement(&self, adv: Option<core::PairingAdvertisement>) {
        let _ = guard(|| self.hooks.set_pairing_advertisement(adv.map(Into::into)));
    }

    fn set_pairing_browsing(&self, on: bool) {
        let _ = guard(|| self.hooks.set_pairing_browsing(on));
    }

    fn local_interfaces(&self) -> Option<Vec<core::LocalInterface>> {
        match guard(|| self.hooks.local_interfaces()) {
            Ok(list) => {
                self.warned.store(false, Ordering::Relaxed);
                list.map(|l| {
                    l.into_iter()
                        .filter_map(|i| {
                            Some(core::LocalInterface {
                                ip: i.ip.parse().ok()?,
                                name: i.name,
                                prefix_len: i.prefix_len,
                            })
                        })
                        .collect()
                })
            }
            Err(_) => {
                // Once per failure streak: this is called every few seconds.
                if !self.warned.swap(true, Ordering::Relaxed) {
                    let _ = guard(|| {
                        self.listener.on_log(
                            LogLevel::Warn,
                            "local_interfaces failed: no network counts as local".into(),
                        )
                    });
                }
                // Not `None`, which means every interface.
                Some(Vec::new())
            }
        }
    }
}

pub(crate) struct Listener(pub Arc<dyn CoreListener>);

impl core::CoreListener for Listener {
    fn on_remote_clip(&self, clip: core::RemoteClip) {
        let _ = guard(|| self.0.on_remote_clip(clip.into()));
    }

    fn on_clear_clip(&self, clear: core::ClearClip) {
        let _ = guard(|| self.0.on_clear_clip(Arc::new(ClearClip(clear))));
    }

    fn on_waiting_clips(&self, waiting: Vec<core::WaitingClip>) {
        let clips = waiting.iter().map(Into::into).collect();
        let _ = guard(|| self.0.on_waiting_clips(clips));
    }

    fn on_peer_state(&self, peer: core::PeerInfo) {
        let _ = guard(|| self.0.on_peer_state(peer.into()));
    }

    fn on_peer_removed(&self, peer: core::DeviceId, reason: core::RemovalReason) {
        let _ = guard(|| self.0.on_peer_removed(peer.to_string(), reason.into()));
    }

    fn on_pairing(&self, update: core::PairingUpdate) {
        if let Some(u) = PairingUpdate::from_core(update) {
            let _ = guard(|| self.0.on_pairing(u));
        }
    }

    fn on_files(&self, event: core::FileEvent) {
        let _ = guard(|| self.0.on_files(event.into()));
    }

    fn on_browsed(&self, id: core::BrowseId, result: Result<core::Listing, core::BrowseError>) {
        let _ = guard(|| self.0.on_browsed(id.0, result.into()));
    }

    fn on_status(&self, status: core::CoreStatus) {
        let _ = guard(|| self.0.on_status(status.into()));
    }

    fn on_log(&self, level: core::LogLevel, message: String) {
        let _ = guard(|| self.0.on_log(level.into(), message));
    }

    fn on_diagnostic(&self, event: core::DiagnosticEvent) {
        if let Some(e) = DiagnosticEvent::from_core(event) {
            let _ = guard(|| self.0.on_diagnostic(e));
        }
    }
}

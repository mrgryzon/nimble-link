// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use nibble_core::{self as core, BrowseId, Core, TransferId};
use zeroize::Zeroizing;

use crate::files::source;
use crate::foreign::{Hooks, Listener, Secrets};
use crate::types::parse_id;
use crate::{
    CopyFile, CoreListener, DeviceIdentity, Diagnostics, DiscoveryEvent, FfiError, FileSource,
    FileStorage, FileTransfer, FolderSharing, ItemId, ListenPolicy, LocalClip, NetworkEvent,
    NibbleConfig, PeerGrants, PeerGrantsChange, PeerInfo, PlatformHooks, SecretStore, Settings,
    ShareError, SharedFolder, SubmitResult, WaitingClip,
};

/// One Nibble Link core per data directory. Destroying it releases the directory and never
/// blocks; call `stop()` and wait for `Stopped` first, or peers get no goodbye, and `flush()`,
/// or commands still queued are lost.
#[derive(uniffi::Object)]
pub struct NibbleCore {
    core: Core,
}

impl fmt::Debug for NibbleCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.core.fmt(f)
    }
}

#[uniffi::export]
impl NibbleCore {
    /// Load or create the identity and state. Blocks for file I/O: not on the main thread.
    #[uniffi::constructor]
    pub fn new(
        config: NibbleConfig,
        secrets: Arc<dyn SecretStore>,
        hooks: Arc<dyn PlatformHooks>,
        listener: Arc<dyn CoreListener>,
        files: Option<Arc<dyn FileStorage>>,
        folders: Option<Arc<dyn FolderSharing>>,
    ) -> Result<Arc<Self>, FfiError> {
        let core = Core::new(
            config.into_core()?,
            Arc::new(Secrets(secrets)),
            Arc::new(Listener(listener.clone())),
            Arc::new(Hooks::new(hooks, listener, files, folders)),
        )?;
        Ok(Arc::new(Self { core }))
    }

    pub fn start(&self) {
        self.core.start();
    }

    pub fn stop(&self) {
        self.core.stop();
    }

    /// Waits (at most `seconds`) until the commands before it are handled and saved: the
    /// second blocking call, not for the main thread. `false` if that took too long.
    pub fn flush(&self, seconds: u32) -> bool {
        self.core.flush(Duration::from_secs(u64::from(seconds)))
    }

    pub fn is_running(&self) -> bool {
        self.core.is_running()
    }

    pub fn identity(&self) -> DeviceIdentity {
        self.core.identity().into()
    }

    pub fn settings(&self) -> Settings {
        self.core.settings().into()
    }

    pub fn set_settings(&self, settings: Settings) -> Result<(), FfiError> {
        Ok(self.core.set_settings(settings.try_into()?)?)
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        self.core.peers().into_iter().map(Into::into).collect()
    }

    pub fn open_pairing_window(&self) -> Result<(), FfiError> {
        Ok(self.core.open_pairing_window()?)
    }

    /// Returns the handle of this attempt's `PairingUpdate`s.
    pub fn pair_from_uri(&self, uri: String) -> Result<u64, FfiError> {
        let uri = Zeroizing::new(uri);
        Ok(self.core.pair_from_uri(&uri)?.0)
    }

    /// Show an 8-digit code; it arrives as `PairingUpdate::Code`.
    pub fn open_pairing_code(&self) -> Result<(), FfiError> {
        Ok(self.core.open_pairing_code()?)
    }

    /// Look for devices that show a code, while their list is on the screen.
    pub fn set_pairing_browsing(&self, on: bool) -> Result<(), FfiError> {
        Ok(self.core.set_pairing_browsing(on)?)
    }

    /// One attempt with the typed `code` at the addresses of **one** device (each `ip:port`).
    /// Returns the handle of its `PairingUpdate`s.
    pub fn pair_from_code(&self, code: String, addresses: Vec<String>) -> Result<u64, FfiError> {
        let code = Zeroizing::new(code);
        let addrs = addresses
            .iter()
            .map(|a| a.parse::<SocketAddr>())
            .collect::<Result<_, _>>()
            .map_err(|_| FfiError::InvalidAddress)?;
        Ok(self.core.pair_from_code(&code, addrs)?.0)
    }

    pub fn cancel_pairing(&self) {
        self.core.cancel_pairing();
    }

    pub fn unpair(&self, device_id: String) -> Result<(), FfiError> {
        Ok(self.core.unpair(&parse_id(&device_id)?)?)
    }

    pub fn set_peer_grants(&self, device_id: String, grants: PeerGrants) -> Result<(), FfiError> {
        Ok(self
            .core
            .set_peer_grants(&parse_id(&device_id)?, grants.into())?)
    }

    /// [`Self::set_peer_grants`] for some of the grants, applied to what the core has when
    /// its turn comes, so quick changes do not undo each other.
    pub fn change_peer_grants(
        &self,
        device_id: String,
        change: PeerGrantsChange,
    ) -> Result<(), FfiError> {
        Ok(self
            .core
            .change_peer_grants(&parse_id(&device_id)?, change.into())?)
    }

    /// Send files; returns the transfer's ID. They wait for a device that is not connected.
    pub fn send_files(
        &self,
        device_id: String,
        files: Vec<Arc<dyn FileSource>>,
    ) -> Result<u64, FfiError> {
        let files = files.into_iter().map(source).collect();
        Ok(self.core.send_files(&parse_id(&device_id)?, files)?.0)
    }

    /// Answer a `FileEvent::Asked`.
    pub fn answer_files(&self, id: u64, accept: bool) {
        self.core.answer_files(TransferId(id), accept);
    }

    /// Stop a transfer; files that have arrived stay.
    pub fn cancel_files(&self, id: u64) {
        self.core.cancel_files(TransferId(id));
    }

    /// The transfers that are not over.
    pub fn file_transfers(&self) -> Vec<FileTransfer> {
        self.core
            .file_transfers()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// Where received files go; `None` without a storage.
    pub fn file_folder(&self) -> Option<String> {
        self.core.file_folder()
    }

    /// `None`: the default folder. Opens the folder: not for the main thread.
    pub fn set_file_folder(&self, folder: Option<String>) -> Result<(), FfiError> {
        Ok(self.core.set_file_folder(folder)?)
    }

    /// Share a folder; what `FolderSharing::resolve` takes. Opens it: not for the main thread.
    pub fn share_folder(&self, folder: String) -> Result<SharedFolder, ShareError> {
        Ok(self.core.share_folder(&folder)?.into())
    }

    /// False: no such folder.
    pub fn unshare_folder(&self, id: u32) -> bool {
        self.core.unshare_folder(id)
    }

    pub fn shared_folders(&self) -> Vec<SharedFolder> {
        self.core
            .shared_folders()
            .into_iter()
            .map(Into::into)
            .collect()
    }

    /// Look into the shared folders of a device; the answer arrives as `on_browsed` with the
    /// returned ID. `folder` 0: the list of them.
    pub fn browse(
        &self,
        device_id: String,
        folder: u32,
        path: Vec<String>,
    ) -> Result<u64, FfiError> {
        Ok(self.core.browse(&parse_id(&device_id)?, folder, path)?.0)
    }

    /// No answer arrives for it any more.
    pub fn cancel_browse(&self, id: u64) {
        self.core.cancel_browse(BrowseId(id));
    }

    /// Copy files from a shared folder; returns the ID of the transfer.
    pub fn copy_files(
        &self,
        device_id: String,
        folder: u32,
        path: Vec<String>,
        files: Vec<CopyFile>,
    ) -> Result<u64, FfiError> {
        let files = files.into_iter().map(|f| (f.name, f.size)).collect();
        let peer = parse_id(&device_id)?;
        Ok(self.core.copy_files(&peer, folder, path, files)?.0)
    }

    pub fn submit_local_clip(&self, clip: LocalClip) -> SubmitResult {
        self.core.submit_local_clip(clip.into()).into()
    }

    /// The received items that wait until the user takes or discards them, the oldest first: at
    /// most one for each device set to [`crate::ReceiveMode::Ask`].
    pub fn waiting_clips(&self) -> Vec<WaitingClip> {
        self.core.waiting_clips().iter().map(Into::into).collect()
    }

    /// The image file of a waiting item, for a small picture of it. `None` if it is text, a
    /// password or gone. Copies up to 20 MiB: not for the main thread.
    pub fn waiting_image(&self, id: ItemId) -> Option<Vec<u8>> {
        let id = core::ItemId::try_from(id).ok()?;
        let waiting = self.core.waiting_clips();
        let clip = waiting.iter().find(|w| w.id == id && !w.sensitive)?;
        clip.image().map(<[u8]>::to_vec)
    }

    /// The user wants a waiting item: it arrives through `on_remote_clip`. If a newer one
    /// replaces it just now, nothing arrives and `on_waiting_clips` tells.
    pub fn take_clip(&self, id: ItemId) -> Result<(), FfiError> {
        Ok(self.core.take_clip(id.try_into()?)?)
    }

    /// The user does not want a waiting item. Its device is not told.
    pub fn discard_clip(&self, id: ItemId) -> Result<(), FfiError> {
        Ok(self.core.discard_clip(id.try_into()?)?)
    }

    /// Drop all waiting items: the user paused the sync without stopping the core.
    pub fn discard_waiting_clips(&self) {
        self.core.discard_waiting_clips();
    }

    pub fn on_discovery(&self, event: DiscoveryEvent) {
        self.core.on_discovery(event.into());
    }

    pub fn on_network(&self, event: NetworkEvent) -> Result<(), FfiError> {
        self.core.on_network(event.try_into()?);
        Ok(())
    }

    /// `address` is `ip:port`, `[ipv6]:port` or `host:port`; no `device_id`: any peer.
    pub fn add_manual_address(
        &self,
        device_id: Option<String>,
        address: String,
    ) -> Result<(), FfiError> {
        let peer = device_id.as_deref().map(parse_id).transpose()?;
        Ok(self.core.add_manual_address(peer, &address)?)
    }

    /// Where to sync; [`NibbleConfig::listen_policy`] sets it for the start.
    pub fn set_listen_policy(&self, policy: ListenPolicy) {
        self.core.set_listen_policy(policy.into());
    }

    /// Running, with nothing bound.
    pub fn is_silent(&self) -> bool {
        self.core.is_silent()
    }

    pub fn set_keep_alive(&self, seconds: u32) {
        // Zero would send pings without pause.
        self.core
            .set_keep_alive(Duration::from_secs(u64::from(seconds.max(1))));
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.core.diagnostics().into()
    }
}

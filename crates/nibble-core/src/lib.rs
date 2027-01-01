// SPDX-License-Identifier: GPL-3.0-or-later
//! Orchestration: peer store, pairing state machine, sessions, runtime, platform traits and the
//! public Rust API used by the daemon, the CLI and (through `nibble-ffi`) the Android app.
//!
//! # Overview
//!
//! ```no_run
//! use std::sync::Arc;
//! use nibble_core::{Core, CoreConfig, CoreListener, FileSecretStore, LocalClip, NoHooks, RemoteClip};
//!
//! struct Printer;
//! impl CoreListener for Printer {
//!     fn on_remote_clip(&self, clip: RemoteClip) {
//!         // write clip.content to the clipboard
//! #       let _ = clip;
//!     }
//! }
//!
//! let cfg = CoreConfig::default();
//! let dir = cfg.resolved_data_dir().expect("home");
//! let secrets = Arc::new(FileSecretStore::in_data_dir(&dir)?);
//! let core = Core::new(cfg, secrets, Arc::new(Printer), Arc::new(NoHooks))?;
//! core.start();
//! core.submit_local_clip(LocalClip::text("hello"));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! - [`Core::new`]`(config, secrets, listener, hooks)` loads (or creates) the identity, our
//!   `disc_key`, the peer store, settings and address cache, and sets up the runtime. Nothing
//!   touches the network until [`Core::start`]; [`Core::stop`] closes everything and can be
//!   followed by another `start`. Both are idempotent.
//! - Queries: [`Core::identity`], [`Core::settings`], [`Core::peers`], [`Core::peer`],
//!   [`Core::diagnostics`], [`Core::is_running`].
//! - Pairing (02): [`Core::open_pairing_window`] (we are R; the URI arrives as
//!   [`PairingUpdate::WindowOpened`]), [`Core::pair_from_uri`] (we are I; returns a
//!   [`PairingHandle`]), [`Core::cancel_pairing`]. With an 8-digit code (02 §2.7):
//!   [`Core::open_pairing_code`], [`Core::set_pairing_browsing`], [`Core::pair_from_code`].
//! - Peers: [`Core::unpair`] (02 §2.5), [`Core::set_peer_grants`],
//!   [`Core::change_peer_grants`], [`Core::add_manual_address`].
//! - Sync: [`Core::submit_local_clip`] → [`SubmitResult`]; received items arrive as
//!   [`CoreListener::on_remote_clip`], TTL clears as [`CoreListener::on_clear_clip`].
//! - Files (11): [`Core::send_files`], [`Core::answer_files`], [`Core::cancel_files`],
//!   [`Core::file_transfers`], [`Core::set_file_folder`]; what happens arrives as
//!   [`CoreListener::on_files`]. The platform stores them ([`PlatformHooks::file_storage`]).
//! - Shared folders (11 §11.8). Ours: [`Core::share_folder`], [`Core::unshare_folder`],
//!   [`Core::shared_folders`], and [`PeerInfo::browse`] for each peer. Those of a peer:
//!   [`Core::browse`] (the answer arrives as [`CoreListener::on_browsed`]) and
//!   [`Core::copy_files`], which is a file transfer like the others. The platform opens them
//!   ([`PlatformHooks::folder_sharing`]).
//! - Platform input: [`Core::on_discovery`] (with [`DiscoveryMode::External`]),
//!   [`Core::on_network`], [`Core::set_keep_alive`], [`Core::set_settings`]; which interfaces
//!   count as local comes from [`PlatformHooks::local_interfaces`] (default: all of the OS).
//!
//! # Threads and blocking (FFI rules, ADR 0002)
//!
//! The core owns a 2-worker tokio runtime. One actor task holds all mutable state and processes
//! commands and events in order. **Every method returns at once**: queries read a snapshot that
//! the actor publishes; commands are queued for the actor. Only these block:
//!
//! | Method | Blocks for |
//! |---|---|
//! | [`Core::new`] | loading the state files and secrets (milliseconds of file I/O) |
//! | [`Core::flush`] | until the queued commands are handled, at most its `timeout` (before a drop; does not wait inside an async context) |
//! | [`Core::shutdown`] | at most its `timeout` + 1 s (CLI and tests; does not wait inside an async context) |
//! | [`Core::set_file_folder`], [`Core::share_folder`] | opening the folder |
//! | all others | never (a short lock on a snapshot) |
//!
//! Commands that the actor cannot carry out are reported through the listener (for example
//! [`PairingUpdate::WindowFailed`], [`CoreStatus::StartFailed`]). Results that need the
//! network (pairing, unpairing, the outcome of a local copy) arrive as events.
//!
//! Events flow through **one** listener interface, [`CoreListener`], called from one dedicated
//! thread (`nibble-events`) in order, never from a tokio worker and never under a lock. A
//! listener may call back into the core. Dropping the [`Core`] never blocks.
//!
//! Received items are acknowledged (`APPLIED`) by the engine when it hands them to
//! [`CoreListener::on_remote_clip`]: there is no `ack_remote_clip`. A platform that fails to
//! write the clipboard just misses that item, as if the user had copied over it.
//!
//! # State on disk
//!
//! See [`store`]: `peers.json`, `state.json`, `files.json`, `addrs.json` in a 0700 data directory (XDG by
//! default, [`CoreConfig::data_dir`] to override, e.g. several CLI peers on one host), every
//! file 0600 and written atomically; secrets only through the [`SecretStore`]
//! ([`FileSecretStore`]: one 0600 file per secret, refused if its mode is wider, 01 §1.6).
//! Loaded state is untrusted: bad entries are dropped and reported as
//! [`DiagnosticEvent::Storage`].
//!
//! # Trust (02 §2.6)
//!
//! Pins change only through a completed pairing (the pairing [`pairing::PeerSink`] adds the pin
//! after persisting the peer) and through removal ([`Core::unpair`], a received `Unpair`, or an
//! authenticated close with `UNPAIRED` on an established session). TLS failures, discovery
//! results and failed pairing attempts are reported as diagnostics and never change trust.
//!
//! # Logging (07 §7.6)
//!
//! Core log lines go to `tracing` and, at or above [`CoreConfig::listener_log_level`], to
//! [`CoreListener::on_log`]. They contain device IDs, item IDs, sizes, codes and addresses only:
//! never clipboard content, file names, content hashes, secrets, discovery keys or pairing URIs. The
//! lower crates (transport, discovery) log to `tracing` only.
//!
//! # Modules
//!
//! - [`pairing`]: the pairing state machines and their transport driver.
//! - [`store`]: the on-disk layout.
//! - The platform traits: [`SecretStore`], [`CoreListener`], [`PlatformHooks`].
#![forbid(unsafe_code)]

mod actor;
mod api;
mod events;
mod files;
mod fsutil;
pub mod pairing;
mod platform;
mod runtime;
mod share;
pub mod store;

pub use api::{
    BindAddr, ClearClip, ClipSource, Content, CoreConfig, CoreError, CoreStatus,
    DEFAULT_MAX_IMAGE_BYTES, DeviceId, DeviceIdentity, DeviceKind, DiagnosticEvent, Diagnostics,
    DiscoveryMode, ImageFormat, IpPrefix, ItemId, ListenPolicy, LocalClip, LogLevel,
    MAX_IMAGE_BYTES_CEILING, NetworkEvent, PairingHandle, PairingUpdate, PeerCounters, PeerGrants,
    PeerGrantsChange, PeerInfo, PeerState, PinFailure, PlatformDiscoveryEvent, PublicKey, RecvMode,
    RemoteClip, RemovalReason, SendMode, Sensitivity, SessionDiag, SessionEnd, Settings,
    SkipReason, StatsSnapshot, SubmitResult, TransportConfig, Via, WaitingClip,
};
pub use files::{
    FREE_SPACE_RESERVE, FileAccess, FileError, FileEvent, FileFailure, FileFolder, FileInfo,
    FilePhase, FileSource, FileStorage, FileTransfer, OpenFile, PartialFile, TransferId,
    sendable_name, stored_name,
};
#[cfg(target_os = "linux")]
pub use files::{LocalFile, LocalFiles};
/// An announced or found window with a code (06 §6.7).
pub use nibble_discovery::{PairingAdvertisement, PairingDevice};
/// The transport's limits for unauthenticated connections, for [`CoreConfig::transport`].
pub use nibble_transport::preauth::PreAuthLimits;
pub use platform::{
    AdvertisedInstance, Buttons, CoreListener, FileSecretStore, LocalInterface, NoHooks,
    NoopNotifier, Notification, Notifier, PlatformHooks, Preview, SecretError, SecretStore,
    WaitingKind,
};
pub use runtime::Core;
#[cfg(target_os = "linux")]
pub use share::LocalShares;
pub use share::{
    BrowseError, BrowseId, FolderBlock, FolderEntry, FolderReader, FolderSharing, Listing,
    ListingEntry, MAX_SHARED_FOLDERS, ShareError, SharedFolder, SharedRoot,
};

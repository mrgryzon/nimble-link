// SPDX-License-Identifier: GPL-3.0-or-later
//! The event thread: every [`CoreListener`] and discovery-hook call is made from one dedicated
//! thread (`nibble-events`), in order, never from a tokio worker and never while a lock is held
//! (ADR 0002, R5). A panicking callback loses only that event. The thread ends when the last
//! sender is gone; it is never joined, so the core can be dropped from inside a callback.
//!
//! Also the core's logger: each line goes to `tracing` and, at or above the configured level,
//! to [`CoreListener::on_log`]. Lines carry device IDs, item IDs, sizes, codes and addresses only
//! (07 §7.6).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc;

use nibble_crypto::DeviceId;
use nibble_discovery::{AdvertisedInstance, PairingAdvertisement, PlatformControl};

use crate::api::{
    ClearClip, CoreStatus, DiagnosticEvent, LogLevel, PairingUpdate, PeerInfo, RemoteClip,
    RemovalReason, WaitingClip,
};
use crate::files::FileEvent;
use crate::platform::{CoreListener, PlatformHooks};
use crate::share::{BrowseError, BrowseId, Listing};

pub(crate) enum Dispatch {
    RemoteClip(RemoteClip),
    Clear(ClearClip),
    Waiting(Vec<WaitingClip>),
    Peer(PeerInfo),
    Removed(DeviceId, RemovalReason),
    Pairing(PairingUpdate),
    Files(FileEvent),
    Browsed(BrowseId, Result<Listing, BrowseError>),
    Status(CoreStatus),
    Log(LogLevel, String),
    Diag(DiagnosticEvent),
    Advertise(Option<AdvertisedInstance>),
    Browse(bool),
    AdvertisePairing(Option<PairingAdvertisement>),
    BrowsePairing(bool),
}

/// Sends to the event thread. Cheap to clone; never blocks.
#[derive(Clone)]
pub(crate) struct EventTx(mpsc::Sender<Dispatch>);

impl std::fmt::Debug for EventTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EventTx")
    }
}

impl EventTx {
    pub(crate) fn spawn(
        listener: Arc<dyn CoreListener>,
        hooks: Arc<dyn PlatformHooks>,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Dispatch>();
        std::thread::Builder::new()
            .name("nibble-events".into())
            .spawn(move || {
                for ev in rx {
                    let l = &*listener;
                    let h = &*hooks;
                    let _ = catch_unwind(AssertUnwindSafe(|| match ev {
                        Dispatch::RemoteClip(c) => l.on_remote_clip(c),
                        Dispatch::Clear(c) => l.on_clear_clip(c),
                        Dispatch::Waiting(w) => l.on_waiting_clips(w),
                        Dispatch::Peer(p) => l.on_peer_state(p),
                        Dispatch::Removed(p, r) => l.on_peer_removed(p, r),
                        Dispatch::Pairing(p) => l.on_pairing(p),
                        Dispatch::Files(f) => l.on_files(f),
                        Dispatch::Browsed(id, r) => l.on_browsed(id, r),
                        Dispatch::Status(s) => l.on_status(s),
                        Dispatch::Log(lv, m) => l.on_log(lv, m),
                        Dispatch::Diag(d) => l.on_diagnostic(d),
                        Dispatch::Advertise(a) => h.set_discovery_advertisement(a),
                        Dispatch::Browse(b) => h.set_discovery_browsing(b),
                        Dispatch::AdvertisePairing(a) => h.set_pairing_advertisement(a),
                        Dispatch::BrowsePairing(b) => h.set_pairing_browsing(b),
                    }));
                }
            })?;
        Ok(Self(tx))
    }

    pub(crate) fn send(&self, d: Dispatch) {
        let _ = self.0.send(d);
    }
}

/// [`PlatformControl`] for the `ExternalFeed`: forwards to the hooks on the event thread.
pub(crate) struct HookControl(pub EventTx);

impl PlatformControl for HookControl {
    fn set_advertisement(&self, instance: Option<AdvertisedInstance>) {
        self.0.send(Dispatch::Advertise(instance));
    }
    fn set_browsing(&self, on: bool) {
        self.0.send(Dispatch::Browse(on));
    }
    fn set_pairing_advertisement(&self, adv: Option<PairingAdvertisement>) {
        self.0.send(Dispatch::AdvertisePairing(adv));
    }
    fn set_pairing_browsing(&self, on: bool) {
        self.0.send(Dispatch::BrowsePairing(on));
    }
}

/// The core's logger.
#[derive(Clone, Debug)]
pub(crate) struct Log {
    tx: EventTx,
    min: LogLevel,
}

impl Log {
    pub(crate) fn new(tx: EventTx, min: LogLevel) -> Self {
        Self { tx, min }
    }

    pub(crate) fn log(&self, level: LogLevel, msg: String) {
        match level {
            LogLevel::Debug => tracing::debug!(target: "nibble_core", "{msg}"),
            LogLevel::Info => tracing::info!(target: "nibble_core", "{msg}"),
            LogLevel::Warn => tracing::warn!(target: "nibble_core", "{msg}"),
            LogLevel::Error => tracing::error!(target: "nibble_core", "{msg}"),
        }
        if level >= self.min {
            self.tx.send(Dispatch::Log(level, msg));
        }
    }

    pub(crate) fn debug(&self, msg: impl Into<String>) {
        self.log(LogLevel::Debug, msg.into());
    }
    pub(crate) fn info(&self, msg: impl Into<String>) {
        self.log(LogLevel::Info, msg.into());
    }
    pub(crate) fn warn(&self, msg: impl Into<String>) {
        self.log(LogLevel::Warn, msg.into());
    }
}

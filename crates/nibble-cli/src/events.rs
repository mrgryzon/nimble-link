// SPDX-License-Identifier: GPL-3.0-or-later
//! Bridge from the core's listener thread to the command loops: every core callback, the stdin
//! reader and the signal thread feed one channel.

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use nibble_core::{
    BrowseError, BrowseId, ClearClip, CoreListener, CoreStatus, DeviceId, DiagnosticEvent,
    FileEvent, FilePhase, FileTransfer, Listing, PairingUpdate, PeerInfo, RemoteClip,
    RemovalReason, WaitingClip,
};

use crate::render::{clean, kind_name};

/// Everything a command loop reacts to.
pub enum Ev {
    Clip(RemoteClip),
    /// The items that wait to be taken, each time the list changes.
    Waiting(Vec<WaitingClip>),
    Peer(PeerInfo),
    Removed(DeviceId, RemovalReason),
    Pairing(PairingUpdate),
    Status(CoreStatus),
    Diag(DiagnosticEvent),
    Files(FileEvent),
    Browsed(BrowseId, Result<Listing, BrowseError>),
    /// One record read from stdin (`run --stdin`).
    Input(Vec<u8>),
    /// Stdin ended.
    InputEof,
    /// SIGINT or SIGTERM.
    Signal,
}

struct Forward(Mutex<Sender<Ev>>);

impl Forward {
    fn send(&self, e: Ev) {
        let _ = self.0.lock().unwrap_or_else(|p| p.into_inner()).send(e);
    }
}

impl CoreListener for Forward {
    fn on_remote_clip(&self, clip: RemoteClip) {
        self.send(Ev::Clip(clip));
    }
    fn on_waiting_clips(&self, waiting: Vec<WaitingClip>) {
        self.send(Ev::Waiting(waiting));
    }
    fn on_clear_clip(&self, _clear: ClearClip) {}
    fn on_peer_state(&self, peer: PeerInfo) {
        self.send(Ev::Peer(peer));
    }
    fn on_peer_removed(&self, peer: DeviceId, reason: RemovalReason) {
        self.send(Ev::Removed(peer, reason));
    }
    fn on_pairing(&self, update: PairingUpdate) {
        self.send(Ev::Pairing(update));
    }
    fn on_status(&self, status: CoreStatus) {
        self.send(Ev::Status(status));
    }
    fn on_diagnostic(&self, event: DiagnosticEvent) {
        self.send(Ev::Diag(event));
    }
    fn on_files(&self, event: FileEvent) {
        self.send(Ev::Files(event));
    }
    fn on_browsed(&self, id: BrowseId, result: Result<Listing, BrowseError>) {
        self.send(Ev::Browsed(id, result));
    }
    // `on_log` is not used: the same lines go to `tracing` (see `-v`).
}

/// The receiving side plus a sender for helper threads.
#[derive(Debug)]
pub struct Hub {
    rx: Receiver<Ev>,
    tx: Sender<Ev>,
}

impl Hub {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { rx, tx }
    }

    pub fn listener(&self) -> std::sync::Arc<dyn CoreListener> {
        std::sync::Arc::new(Forward(Mutex::new(self.tx.clone())))
    }

    pub fn sender(&self) -> Sender<Ev> {
        self.tx.clone()
    }

    /// The next event, or `None` at `deadline`.
    pub fn next_until(&self, deadline: Instant) -> Option<Ev> {
        let left = deadline.saturating_duration_since(Instant::now());
        self.rx.recv_timeout(left).ok()
    }

    /// The next event, waiting as long as it takes (`None` only if every sender is gone).
    pub fn next_blocking(&self) -> Option<Ev> {
        self.rx.recv().ok()
    }
}

/// Print a status event to stderr (names are untrusted and cleaned; never content).
pub fn note(ev: &Ev, verbose: bool) {
    match ev {
        Ev::Peer(p) => eprintln!(
            "peer: {} [{}] ({}) {}",
            clean(&p.name),
            kind_name(p.kind),
            p.id,
            match p.state {
                nibble_core::PeerState::Connected => "connected",
                nibble_core::PeerState::Unconfirmed => "unconfirmed",
                nibble_core::PeerState::Offline => "offline",
            }
        ),
        Ev::Removed(id, why) => eprintln!(
            "peer removed: {id} ({})",
            match why {
                RemovalReason::Local => "removed here",
                RemovalReason::ByPeer => "removed by the peer",
            }
        ),
        Ev::Status(CoreStatus::Started { local_addr, .. }) => {
            eprintln!("listening on {local_addr}");
        }
        Ev::Status(CoreStatus::StartFailed { error }) => eprintln!("start failed: {error}"),
        Ev::Status(CoreStatus::Silent) => eprintln!("silent: not listening"),
        Ev::Status(CoreStatus::Stopped) => eprintln!("stopped"),
        Ev::Diag(d) => match d {
            DiagnosticEvent::SessionUp {
                peer,
                remote,
                we_dialed,
            } => eprintln!(
                "session up: {peer} at {remote} ({})",
                if *we_dialed { "we dialed" } else { "inbound" }
            ),
            DiagnosticEvent::SessionDown { peer, reason } => {
                eprintln!("session down: {peer} ({reason:?})");
            }
            DiagnosticEvent::PinFailure { peer, remote, kind } => {
                eprintln!("pin failure from {remote} ({kind:?}, peer {peer:?})");
            }
            DiagnosticEvent::Storage { problem } => eprintln!("storage: {}", clean(problem)),
            DiagnosticEvent::UnpairNotPersisted { peer, problem } => eprintln!(
                "unpair of {peer} did not stick (it returns after a restart): {}",
                clean(problem)
            ),
            DiagnosticEvent::Sync(e) if verbose => eprintln!("sync: {e:?}"),
            DiagnosticEvent::Sync(_) => {}
        },
        Ev::Files(FileEvent::Ended(t)) => files_ended(t),
        Ev::Files(_) => {}
        Ev::Browsed(..)
        | Ev::Clip(_)
        | Ev::Waiting(_)
        | Ev::Pairing(_)
        | Ev::Input(_)
        | Ev::InputEof
        | Ev::Signal => {}
    }
}

/// Print what became of each file. Names are the peer's text and cleaned.
pub fn files_ended(t: &FileTransfer) {
    let FilePhase::Ended { saved, failed } = &t.phase else {
        return;
    };
    for name in saved {
        match &t.folder {
            Some(folder) => eprintln!("received {} (in {folder})", clean(name)),
            None => eprintln!("sent {}", clean(name)),
        }
    }
    for (i, why) in failed {
        // The names are not known yet if a file could not even be opened.
        let name = t.names.get(*i as usize).map_or("", String::as_str);
        let name = if name.is_empty() {
            format!("file {}", i + 1)
        } else {
            clean(name)
        };
        eprintln!(
            "not {}: {name}: {why}",
            if t.incoming { "received" } else { "sent" }
        );
    }
}

/// Spawn the thread that turns SIGINT/SIGTERM into [`Ev::Signal`]. A second signal exits at
/// once with status 130.
pub fn spawn_signals(tx: Sender<Ev>) {
    let _ = std::thread::Builder::new()
        .name("nibble-signals".into())
        .spawn(move || {
            use tokio::signal::unix::{SignalKind, signal};
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let (Ok(mut int), Ok(mut term)) = (
                    signal(SignalKind::interrupt()),
                    signal(SignalKind::terminate()),
                ) else {
                    return;
                };
                tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
                let _ = tx.send(Ev::Signal);
                tokio::select! { _ = int.recv() => {}, _ = term.recv() => {} }
                std::process::exit(130);
            });
        });
}

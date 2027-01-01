// SPDX-License-Identifier: GPL-3.0-or-later
//! The async driver: runs [`Responder`] and [`Initiator`] on a [`Transport`].
//!
//! - **R:** [`PairingService::open_window`] (or [`PairingService::open_code_window`]) opens the state machine's window *and* the
//!   transport's (`nibble-pair/1` is offered from then on) and returns the URI;
//!   [`PairingService::cancel_window`] ends it. A background task accepts the window's
//!   connections, runs one small task per connection (frames in, sends and closes out), and
//!   feeds deadlines into the state machine. When the window ends, the transport window is
//!   dropped, so the ALPN is no longer offered.
//! - **I:** [`PairingService::pair_from_uri`] runs one attempt to its end and returns the
//!   result; [`PairingService::pair_from_code`] does the same with a code. Dropping the future aborts the attempt (the connection is dropped).
//! - Peers go to a [`PeerSink`]; the core's stores the peer and adds the pin.
//!   [`MemoryPeerStore`] is an in-memory one for tests (re-pairing replaces name, kind,
//!   `disc_key`, addresses and the unconfirmed flag, and keeps everything else).
//! - Progress and results of both roles go to the event channel returned by
//!   [`PairingService::start`].

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::pending;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nibble_crypto::{DeviceId, PairingCode};
use nibble_proto::v1::PairEnvelope;
use nibble_transport::{CloseCode, PairIoError, PairingConn, PairingWindow, Transport, Via};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

use super::{
    ConnId, InitiatorEvent, LocalInfo, OsSecrets, PairClose, PairFailure, PairedInfo,
    PairingPolicy, PeerPaired,
};
use crate::pairing::initiator::{Initiator, InitiatorOutput};
use crate::pairing::responder::{
    Lockout, OpenError, OpenedCode, OpenedWindow, Responder, ResponderEvent, ResponderOutput,
};

/// Storing a paired peer failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("storing the peer failed: {0}")]
pub struct StoreError(pub String);

/// Where completed pairings go: the peer store persists the peer and adds `pk` to the
/// pin set. Called on R after `PairComplete` (before `PAIRED` is sent) and on I after `mac_R`
/// verified (before `PairComplete` is sent). If `pk` is already a peer, replace its name, kind,
/// `disc_key`, addresses and unconfirmed flag, and keep everything else (02 §2.4).
pub trait PeerSink: Send + Sync + 'static {
    /// Persist `peer`. An error makes pairing fail (R closes with `PAIRING_FAILED`, I does not
    /// send `PairComplete`).
    fn store(&self, peer: &PeerPaired) -> Result<(), StoreError>;
}

/// A stored peer in [`MemoryPeerStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPeer {
    /// What pairing stored.
    pub pairing: PeerPaired,
    /// Stand-in for the per-peer state pairing must not touch (grants, settings): kept on
    /// re-pairing.
    pub settings: BTreeMap<String, String>,
}

/// An in-memory [`PeerSink`] for tests.
#[derive(Debug, Default)]
pub struct MemoryPeerStore {
    peers: Mutex<BTreeMap<DeviceId, StoredPeer>>,
    fail: std::sync::atomic::AtomicBool,
}

impl MemoryPeerStore {
    /// An empty store.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<DeviceId, StoredPeer>> {
        self.peers.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The stored peer with this ID.
    pub fn get(&self, id: &DeviceId) -> Option<StoredPeer> {
        self.lock().get(id).cloned()
    }

    /// Number of peers.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// True if no peer is stored.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Set a per-peer setting (tests of the re-pairing rule).
    pub fn set_setting(&self, id: &DeviceId, key: &str, value: &str) {
        if let Some(p) = self.lock().get_mut(id) {
            p.settings.insert(key.to_owned(), value.to_owned());
        }
    }

    /// Make every following store fail (or succeed again).
    pub fn set_failing(&self, fail: bool) {
        self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

impl PeerSink for MemoryPeerStore {
    fn store(&self, peer: &PeerPaired) -> Result<(), StoreError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError("store failing (test)".into()));
        }
        let mut peers = self.lock();
        peers
            .entry(peer.pk.device_id())
            .and_modify(|p| p.pairing = peer.clone())
            .or_insert_with(|| StoredPeer {
                pairing: peer.clone(),
                settings: BTreeMap::new(),
            });
        Ok(())
    }
}

/// An event from either role.
#[derive(Debug, Clone)]
pub enum PairingEvent {
    /// From the responder (window, connections, result).
    Responder(ResponderEvent),
    /// From an initiator attempt.
    Initiator(InitiatorEvent),
}

enum Cmd {
    Open {
        addrs: Vec<SocketAddr>,
        reply: oneshot::Sender<Result<OpenedWindow, OpenError>>,
    },
    OpenCode {
        reply: oneshot::Sender<Result<OpenedCode, OpenError>>,
    },
    Cancel,
    SetLocal(Box<LocalInfo>),
}

enum ConnCmd {
    Send(PairEnvelope),
    Close { how: PairClose, linger: bool },
}

enum ConnEv {
    Frame(ConnId, PairEnvelope),
    Closed(ConnId),
}

/// The lockout for codes and the clock it is measured with. Hand the same one to every
/// [`PairingService`] of a process, or closing and opening the transport would end the lockout.
#[derive(Debug, Clone)]
pub struct LockoutMemory {
    base: Instant,
    state: Arc<Mutex<Lockout>>,
}

impl Default for LockoutMemory {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            state: Arc::default(),
        }
    }
}

impl LockoutMemory {
    fn lock(&self) -> std::sync::MutexGuard<'_, Lockout> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Pairing on one transport, both roles. Cheap to clone.
#[derive(Clone)]
pub struct PairingService {
    cmd: mpsc::UnboundedSender<Cmd>,
    transport: Transport,
    local: Arc<Mutex<LocalInfo>>,
    sink: Arc<dyn PeerSink>,
    events: mpsc::UnboundedSender<PairingEvent>,
    policy: PairingPolicy,
}

impl fmt::Debug for PairingService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingService").finish_non_exhaustive()
    }
}

fn ms(base: Instant) -> u64 {
    u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl PairingService {
    /// Start the responder task on `transport` (no window is open). Must be called inside a
    /// tokio runtime.
    pub fn start(
        transport: Transport,
        local: LocalInfo,
        sink: Arc<dyn PeerSink>,
        policy: PairingPolicy,
        lockout: LockoutMemory,
    ) -> (Self, mpsc::UnboundedReceiver<PairingEvent>) {
        let (cmd, cmd_rx) = mpsc::unbounded_channel();
        let (events, ev_rx) = mpsc::unbounded_channel();
        let sm = Responder::new(local.clone(), policy, OsSecrets);
        tokio::spawn(responder_task(
            transport.clone(),
            sm,
            sink.clone(),
            events.clone(),
            cmd_rx,
            policy,
            lockout,
        ));
        (
            Self {
                cmd,
                transport,
                local: Arc::new(Mutex::new(local)),
                sink,
                events,
                policy,
            },
            ev_rx,
        )
    }

    /// Replace the local values (name, kind, `disc_key`) for later pairings.
    pub fn set_local(&self, local: LocalInfo) {
        *self.local.lock().unwrap_or_else(|p| p.into_inner()) = local.clone();
        let _ = self.cmd.send(Cmd::SetLocal(Box::new(local)));
    }

    /// Open a pairing window (explicit user action) for `addrs`, R's local-scope listening
    /// addresses, most likely first. The returned URI is a secret (02 §2.1).
    ///
    /// Asked for when this is called, not when the future is polled: the last call wins, and
    /// [`PairingService::cancel_window`] after it cancels it.
    pub fn open_window(
        &self,
        addrs: Vec<SocketAddr>,
    ) -> impl Future<Output = Result<OpenedWindow, OpenError>> + use<> {
        let (reply, rx) = oneshot::channel();
        let _ = self.cmd.send(Cmd::Open { addrs, reply });
        async move {
            rx.await
                .unwrap_or(Err(OpenError::Uri(nibble_crypto::GenerateError::NoAddress)))
        }
    }

    /// Open a window for an 8-digit code (explicit user action, 02 §2.7).
    /// In the order of the calls, like [`PairingService::open_window`].
    pub fn open_code_window(&self) -> impl Future<Output = Result<OpenedCode, OpenError>> + use<> {
        let (reply, rx) = oneshot::channel();
        let _ = self.cmd.send(Cmd::OpenCode { reply });
        async move {
            rx.await
                .unwrap_or(Err(OpenError::LockedOut { retry_in_ms: 0 }))
        }
    }

    /// Close the window (the pairing UI was hidden).
    pub fn cancel_window(&self) {
        let _ = self.cmd.send(Cmd::Cancel);
    }

    /// Pair with the device named in `uri`, which the user scanned or pasted in our own pairing
    /// UI (and confirmed, if it arrived from an OS handler; 02 §2.1). Runs to the end.
    pub async fn pair_from_uri(&self, uri: &str) -> Result<Box<PairedInfo>, PairFailure> {
        self.run(Initiator::start(0, uri, self.local(), self.policy)?)
            .await
    }

    /// Pair with the device at `addrs` that shows `code` (02 §2.7): one connection and one guess,
    /// never a second try. Runs to the end.
    pub async fn pair_from_code(
        &self,
        code: PairingCode,
        addrs: Vec<SocketAddr>,
    ) -> Result<Box<PairedInfo>, PairFailure> {
        let local = self.local();
        self.run(Initiator::start_code(0, code, addrs, local, self.policy))
            .await
    }

    fn local(&self) -> LocalInfo {
        self.local.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    async fn run(&self, mut sm: Initiator) -> Result<Box<PairedInfo>, PairFailure> {
        let base = Instant::now();
        let mut conn: Option<PairingConn> = None;
        let linger = Duration::from_millis(self.policy.reject_linger_ms);
        loop {
            while let Some(o) = sm.poll_output() {
                match o {
                    InitiatorOutput::Dial { pk, addrs } => {
                        let dialed = match pk {
                            Some(pk) => self.transport.dial_pairing(pk, &addrs).await,
                            None => self.transport.dial_pairing_code(&addrs).await,
                        };
                        match dialed {
                            Ok(pc) => {
                                let (peer, binding, remote) = (
                                    *pc.peer_key(),
                                    pc.channel_binding().clone(),
                                    pc.remote_address(),
                                );
                                conn = Some(pc);
                                sm.dialed(ms(base), peer, binding, remote);
                            }
                            Err(e) => sm.dial_failed(ms(base), e),
                        }
                    }
                    InitiatorOutput::Send(msg) => {
                        if let Some(c) = conn.as_mut()
                            && let Err(e) = c.send(&msg).await
                        {
                            sm.closed(ms(base), close_code(&e));
                        }
                    }
                    InitiatorOutput::Close { how, linger: l } => {
                        if let Some(c) = conn.take() {
                            if l {
                                let _ = timeout(linger, c.closed()).await;
                            }
                            c.close(how);
                        }
                    }
                    InitiatorOutput::Store(peer) => {
                        let ok = self.sink.store(&peer).is_ok();
                        sm.stored(ms(base), ok);
                    }
                    InitiatorOutput::Event(e) => {
                        let done = match &e {
                            InitiatorEvent::Finished(r) => Some(r.clone()),
                            _ => None,
                        };
                        let _ = self.events.send(PairingEvent::Initiator(e));
                        if let Some(r) = done {
                            return r;
                        }
                    }
                }
            }
            let deadline = sm.next_deadline().map(|d| base + Duration::from_millis(d));
            let Some(c) = conn.as_mut() else {
                // Not finished but no connection: cannot happen; end the attempt.
                sm.closed(ms(base), None);
                continue;
            };
            tokio::select! {
                r = c.recv() => match r {
                    Ok(m) => sm.frame(ms(base), m),
                    Err(e) => sm.closed(ms(base), close_code(&e)),
                },
                () = sleep_opt(deadline) => sm.tick(ms(base)),
            }
        }
    }
}

fn close_code(e: &PairIoError) -> Option<CloseCode> {
    match e {
        PairIoError::Closed(c) => *c,
        _ => None,
    }
}

async fn sleep_opt(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

async fn accept(w: &mut Option<(u64, PairingWindow)>) -> Option<PairingConn> {
    match w {
        Some((_, w)) => w.accept().await,
        None => pending().await,
    }
}

async fn responder_task(
    transport: Transport,
    mut sm: Responder<OsSecrets>,
    sink: Arc<dyn PeerSink>,
    events: mpsc::UnboundedSender<PairingEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    policy: PairingPolicy,
    lockout: LockoutMemory,
) {
    let base = lockout.base;
    sm.set_lockout(*lockout.lock());
    let mut window: Option<(u64, PairingWindow)> = None;
    let mut conns: HashMap<ConnId, mpsc::UnboundedSender<ConnCmd>> = HashMap::new();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let mut next_conn: ConnId = 0;
    let linger = Duration::from_millis(policy.reject_linger_ms);
    loop {
        let deadline = sm.next_deadline().map(|d| base + Duration::from_millis(d));
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None => break,
                Some(Cmd::Open { addrs, reply }) => {
                    let r = sm.open(ms(base), &addrs);
                    // The old window's outputs (Replaced) first, so its StopOffering does not
                    // hit the new transport window.
                    drain(&mut sm, &mut window, &mut conns, &*sink, &events, base);
                    if let Ok(w) = &r {
                        drop(window.take());
                        window = Some((w.window, transport.open_pairing_window().await));
                    }
                    let _ = reply.send(r);
                }
                Some(Cmd::OpenCode { reply }) => {
                    let r = sm.open_code(ms(base));
                    drain(&mut sm, &mut window, &mut conns, &*sink, &events, base);
                    if let Ok(w) = &r {
                        drop(window.take());
                        window = Some((w.window, transport.open_pairing_window().await));
                    }
                    let _ = reply.send(r);
                }
                Some(Cmd::Cancel) => sm.cancel(ms(base)),
                Some(Cmd::SetLocal(l)) => sm.set_local(*l),
            },
            pc = accept(&mut window) => match pc {
                Some(pc) => {
                    next_conn += 1;
                    let id = next_conn;
                    let (tx, rx) = mpsc::unbounded_channel();
                    conns.insert(id, tx);
                    sm.connection(
                        ms(base),
                        id,
                        *pc.peer_key(),
                        pc.channel_binding().clone(),
                        pc.remote_address(),
                        pc.via() == Via::Udp,
                    );
                    tokio::spawn(conn_task(pc, id, rx, ev_tx.clone(), linger));
                }
                None => window = None,
            },
            Some(ev) = ev_rx.recv() => match ev {
                ConnEv::Frame(id, msg) => sm.frame(ms(base), id, msg),
                ConnEv::Closed(id) => {
                    conns.remove(&id);
                    sm.closed(ms(base), id);
                }
            },
            () = sleep_opt(deadline) => sm.tick(ms(base)),
        }
        // Before the events: whoever hears of the closed window finds the lockout in place.
        *lockout.lock() = sm.lockout();
        drain(&mut sm, &mut window, &mut conns, &*sink, &events, base);
        *lockout.lock() = sm.lockout();
    }
}

fn drain(
    sm: &mut Responder<OsSecrets>,
    window: &mut Option<(u64, PairingWindow)>,
    conns: &mut HashMap<ConnId, mpsc::UnboundedSender<ConnCmd>>,
    sink: &dyn PeerSink,
    events: &mpsc::UnboundedSender<PairingEvent>,
    base: Instant,
) {
    while let Some(o) = sm.poll_output() {
        match o {
            ResponderOutput::Send { conn, msg } => {
                if let Some(tx) = conns.get(&conn) {
                    let _ = tx.send(ConnCmd::Send(msg));
                }
            }
            ResponderOutput::Close { conn, how, linger } => {
                if let Some(tx) = conns.remove(&conn) {
                    let _ = tx.send(ConnCmd::Close { how, linger });
                }
            }
            ResponderOutput::Store { conn, peer } => {
                let ok = sink.store(&peer).is_ok();
                sm.stored(ms(base), conn, ok);
            }
            ResponderOutput::StopOffering { window: id } => {
                if window.as_ref().is_some_and(|(w, _)| *w == id) {
                    *window = None;
                }
            }
            ResponderOutput::Event(e) => {
                let _ = events.send(PairingEvent::Responder(e));
            }
        }
    }
}

/// Owns one responder-side connection: forwards frames, performs sends and the close.
async fn conn_task(
    mut pc: PairingConn,
    id: ConnId,
    mut rx: mpsc::UnboundedReceiver<ConnCmd>,
    ev: mpsc::UnboundedSender<ConnEv>,
    linger: Duration,
) {
    loop {
        tokio::select! {
            biased;
            cmd = rx.recv() => match cmd {
                Some(ConnCmd::Send(msg)) => {
                    if pc.send(&msg).await.is_err() {
                        pc.close(PairClose::Failed);
                        let _ = ev.send(ConnEv::Closed(id));
                        return;
                    }
                }
                Some(ConnCmd::Close { how, linger: l }) => {
                    if l {
                        let _ = timeout(linger, pc.closed()).await;
                    }
                    pc.close(how);
                    return;
                }
                None => {
                    pc.close(PairClose::Failed);
                    return;
                }
            },
            r = pc.recv() => match r {
                Ok(msg) => {
                    let _ = ev.send(ConnEv::Frame(id, msg));
                }
                Err(_) => {
                    pc.close(PairClose::Failed);
                    let _ = ev.send(ConnEv::Closed(id));
                    return;
                }
            },
        }
    }
}

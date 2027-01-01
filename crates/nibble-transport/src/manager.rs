// SPDX-License-Identifier: GPL-3.0-or-later
//! The endpoint and connection manager: one quinn endpoint on one socket, the accept path
//! (pre-auth admission, handshake deadline, ALPN authorization), outgoing dials driven by the
//! pure dial rule ([`crate::dial::PeerLink`]), and the [`Transport`] handle for the layer above.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use nibble_crypto::tls::{SERVER_NAME, server_name};
use nibble_crypto::{
    ALPN_SESSION_V1, Authorized, DeviceId, Identity, PublicKey, ServerAuth, SharedPins,
    code_client_config, pairing_client_config, peer_public_key_from_identity,
    session_client_config, session_server_config, window_server_config,
};
use nibble_proto::v1::{Capability, ClipRequest, FileRequest, FsRequest, Hello, envelope};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, ConnectionError, Endpoint, EndpointConfig, Incoming};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout};

use crate::codes::{CloseCode, TLS_BAD_CERTIFICATE};
use crate::config::{
    BindAddr, BindConfig, BindHook, LocalInfo, TransportConfig, handshake_transport_config,
    tcp_transport_config,
};
use crate::dial::{Action, ConnEnd, ConnId, ConnIds, Ctx, DownReason, PeerLink, SplitMix, Via};
use crate::event::{
    FileItem, PinFailure, PingError, PullError, Rtt, SendError, ServeError, SessionEnd,
    SessionInfo, TransportEvent,
};
use crate::fs::{self, FsError, FsList};
use crate::pairing::{PairDialError, PairRole, PairSlot, PairingConn, PairingWindow, WindowGuard};
use crate::preauth::{Admission, PreAuth, SourceKey};
use crate::scope::LocalScope;
use crate::session::{self, ConnCmd, ConnEvent, PullExpect, SessionSetup};
use crate::socket::{Bound, FilteredSocket, RecvFilter, bind_udp};
use crate::tcp::{self, Carrier, TcpMux, real_addr};

/// Messages to the manager from its own tasks.
#[derive(Debug)]
pub(crate) enum Internal {
    Conn(ConnId, ConnEvent),
    DialDone {
        conn: ConnId,
        result: Result<(Connection, Option<Carrier>), DialFail>,
    },
    Inbound {
        conn: Connection,
        carrier: Option<Carrier>,
        peer: PublicKey,
        done: Instant,
    },
    InboundStarted(IpAddr),
    InboundEnded(IpAddr),
    PinFailure {
        peer: Option<DeviceId>,
        remote: SocketAddr,
        kind: PinFailure,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DialFail {
    Timeout,
    WrongKey,
    Other,
}

enum Command {
    SetPeer {
        pk: PublicKey,
        caps: Option<Vec<Capability>>,
    },
    RemovePeer {
        peer: DeviceId,
        code: CloseCode,
    },
    Unpair {
        peer: DeviceId,
        done: oneshot::Sender<()>,
    },
    SetAddresses {
        peer: DeviceId,
        addrs: Vec<SocketAddr>,
        from_discovery: bool,
    },
    SkipGrace(DeviceId),
    NetworkChanged,
    SetKeepAlive(Duration),
    SetLocalInfo(LocalInfo),
    ToSession {
        peer: DeviceId,
        cmd: ConnCmd,
    },
    OpenWindow {
        reply: oneshot::Sender<(u64, mpsc::Receiver<PairingConn>)>,
    },
    CloseWindow(u64),
    Sessions {
        reply: oneshot::Sender<Vec<(DeviceId, bool)>>,
    },
    Shutdown {
        done: oneshot::Sender<()>,
    },
    /// Test only: does the manager hold state for `peer`?
    #[cfg(test)]
    HasPeer {
        peer: DeviceId,
        reply: oneshot::Sender<bool>,
    },
}

/// Counters for diagnostics and tests.
#[derive(Debug, Default)]
pub struct Stats {
    /// Datagrams dropped by the receive filter (non-local sources).
    pub dropped_datagrams: Arc<AtomicU64>,
    /// New inbound attempts dropped by the pre-auth rules.
    pub dropped_attempts: AtomicU64,
    /// QUIC Retry packets sent.
    pub retries: AtomicU64,
    /// Inbound handshakes in flight now.
    pub inbound_inflight: AtomicUsize,
    /// Inbound handshakes abandoned at the deadline.
    pub handshake_timeouts: AtomicU64,
    /// Inbound connections closed by the ALPN authorization (03 §3.3).
    pub unauthorized: AtomicU64,
    /// Pairing connections refused (no window, or 2 already open).
    pub pairing_refused: AtomicU64,
    /// TCP connections we started to dial.
    pub tcp_dialed: AtomicU64,
    /// TCP connections accepted (they passed the pre-auth rules).
    pub tcp_accepted: AtomicU64,
    /// TCP connections closed at once by the pre-auth rules.
    pub tcp_refused: AtomicU64,
}

/// A snapshot of the transport counters ([`Transport::stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatsSnapshot {
    /// Datagrams dropped by the receive filter.
    pub dropped_datagrams: u64,
    /// New inbound attempts dropped by the pre-auth rules.
    pub dropped_attempts: u64,
    /// QUIC Retry packets sent.
    pub retries: u64,
    /// Inbound handshakes in flight.
    pub inbound_inflight: usize,
    /// Inbound handshakes abandoned at the deadline.
    pub handshake_timeouts: u64,
    /// Inbound connections closed by the ALPN authorization.
    pub unauthorized: u64,
    /// Pairing connections refused.
    pub pairing_refused: u64,
    /// TCP connections we started to dial (03 §3.9).
    pub tcp_dialed: u64,
    /// TCP connections accepted.
    pub tcp_accepted: u64,
    /// TCP connections closed at once by the pre-auth rules.
    pub tcp_refused: u64,
    /// TCP connections open now.
    pub tcp_open: usize,
}

struct Window {
    id: u64,
    tx: mpsc::Sender<PairingConn>,
}

/// The TCP side of the endpoint (03 §3.9): its own quinn endpoint, on TCP connections.
struct TcpSide {
    mux: Arc<TcpMux>,
    endpoint: Endpoint,
    /// The accept loop of each address; replaced by a rebind. `None`: it could not be bound.
    listeners: Mutex<HashMap<SocketAddr, Option<AbortHandle>>>,
}

impl TcpSide {
    fn listening(&self, new: HashMap<SocketAddr, Option<AbortHandle>>) {
        let old = std::mem::replace(
            &mut *self.listeners.lock().unwrap_or_else(|p| p.into_inner()),
            new,
        );
        for l in old.into_values().flatten() {
            l.abort();
        }
    }
}

/// UDP handshakes in flight, oldest first, each with the signal to give its place up.
type UdpHandshakes = Mutex<Vec<(SourceKey, Arc<Notify>)>>;

struct Shared {
    udp: Mutex<Arc<FilteredSocket>>,
    tcp: TcpSide,
    udp_handshakes: UdpHandshakes,
    int_tx: mpsc::Sender<Internal>,
    identity: Arc<Identity>,
    scope: LocalScope,
    stats: Stats,
    preauth: Mutex<PreAuth>,
    auth: ServerAuth,
    window: Mutex<Option<Window>>,
    pairing_live: Arc<AtomicUsize>,
    cfg: TransportConfig,
    start: Instant,
    bound: Mutex<Bound>,
    /// Test hook (SR2-03): pause an authorized inbound session between the handshake and the
    /// handoff to the manager. Not compiled outside unit tests.
    #[cfg(test)]
    handoff_gate: Mutex<Option<tests::HandoffGate>>,
}

impl Shared {
    fn ms(&self) -> u64 {
        Instant::now().duration_since(self.start).as_millis() as u64
    }
}

/// The transport. Cheap to clone; all clones drive the same endpoint.
#[derive(Clone)]
pub struct Transport {
    shared: Arc<Shared>,
    endpoint: Endpoint,
    cmd: mpsc::UnboundedSender<Command>,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport")
            .field("local", &self.local_addr())
            .finish_non_exhaustive()
    }
}

/// Starting the transport failed.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Binding the socket failed (including a failing bind hook).
    #[error("bind: {0}")]
    Bind(#[from] std::io::Error),
    /// The TLS configs could not be built.
    #[error("tls: {0}")]
    Tls(String),
}

/// One setup for UDP and for TCP: the same TLS config, only the packet size differs (and a
/// connection inside TCP cannot migrate).
#[derive(Clone)]
struct PerVia<T> {
    udp: T,
    tcp: T,
}

fn quic_server(
    tls: rustls::ServerConfig,
    cfg: &TransportConfig,
) -> Result<PerVia<quinn::ServerConfig>, StartError> {
    let quic =
        QuicServerConfig::try_from(Arc::new(tls)).map_err(|e| StartError::Tls(e.to_string()))?;
    let mut udp = quinn::ServerConfig::with_crypto(Arc::new(quic));
    udp.transport_config(Arc::new(handshake_transport_config(&cfg.timeouts)));
    udp.migration(true);
    // We decide about every Incoming at once; keep quinn's own queue small.
    udp.max_incoming(64);
    let mut tcp = udp.clone();
    tcp.transport_config(Arc::new(tcp_transport_config(&cfg.timeouts)));
    tcp.migration(false);
    Ok(PerVia { udp, tcp })
}

fn quic_client(
    tls: rustls::ClientConfig,
    cfg: &TransportConfig,
) -> Option<PerVia<quinn::ClientConfig>> {
    let quic = QuicClientConfig::try_from(Arc::new(tls)).ok()?;
    let mut udp = quinn::ClientConfig::new(Arc::new(quic));
    udp.transport_config(Arc::new(handshake_transport_config(&cfg.timeouts)));
    let mut tcp = udp.clone();
    tcp.transport_config(Arc::new(tcp_transport_config(&cfg.timeouts)));
    Some(PerVia { udp, tcp })
}

fn make_filter(scope: LocalScope, extra: Option<crate::config::DatagramFilter>) -> RecvFilter {
    Arc::new(move |src: SocketAddr, _dst: Option<IpAddr>| {
        scope.contains(src.ip()) && extra.as_ref().is_none_or(|f| f(src))
    })
}

fn bound_ip(b: &BindConfig) -> Option<IpAddr> {
    match b.addr {
        BindAddr::Specific(ip) => Some(ip),
        BindAddr::Wildcard => None,
    }
}

/// How often an ephemeral port is chosen again because only its TCP side is taken.
const PORT_TRIES: usize = 4;
/// Pauses before the goodbye is sent again ([`Transport::shutdown`]).
const GOODBYE_AGAIN_MS: [u64; 3] = [50, 100, 150];

/// What [`listen_tcp`] did for each address. `None`: it could not be bound.
type Listening = Vec<(SocketAddr, Option<TcpListener>)>;

/// Where to listen for TCP next to the UDP socket `udp`, if that is not simply the same address:
/// UDP answers nobody outside the chosen networks, but the kernel completes every TCP handshake
/// before we see it, so a port on all addresses could be found from the other networks (SR4-02).
fn chosen_tcp_addrs(scope: &LocalScope, udp: SocketAddr) -> Option<Vec<SocketAddr>> {
    if !udp.ip().is_unspecified() {
        return None;
    }
    let ips = scope.chosen_addrs()?.into_iter();
    Some(
        ips.filter(|ip| ip.is_ipv4() || udp.is_ipv6())
            .map(|ip| SocketAddr::new(ip, udp.port()))
            .collect(),
    )
}

/// Bind UDP and, on the same port and address (or the chosen ones), TCP. TCP is optional: without
/// it we cannot be reached where UDP is blocked, and nothing else changes.
fn bind_both(
    bind: &BindConfig,
    scope: &LocalScope,
    hook: Option<&BindHook>,
) -> std::io::Result<(std::net::UdpSocket, Listening, Bound)> {
    let mut tries = PORT_TRIES;
    loop {
        tries -= 1;
        let (udp, mut bound) = bind_udp(bind, hook)?;
        // Any other free port does as well, unless this one is the install's own.
        let any_port = bind.port == 0 || !bound.preferred_port;
        let addrs = chosen_tcp_addrs(scope, bound.local).unwrap_or_else(|| vec![bound.local]);
        let results: Vec<_> = addrs
            .into_iter()
            .map(|a| (a, tcp::listen(a, hook)))
            .collect();
        let taken = |r: &std::io::Result<TcpListener>| matches!(r, Err(e) if e.kind() == std::io::ErrorKind::AddrInUse);
        if any_port && tries > 0 && results.iter().any(|(_, r)| taken(r)) {
            continue;
        }
        let listening: Listening = results
            .into_iter()
            .map(|(a, r)| (a, r.inspect_err(|e| warn_not_listening(a, e)).ok()))
            .collect();
        bound.tcp = listening.is_empty() || listening.iter().any(|(_, l)| l.is_some());
        return Ok((udp, listening, bound));
    }
}

/// Without the address: the log may be shown to others.
fn warn_not_listening(addr: SocketAddr, e: &std::io::Error) {
    tracing::warn!(port = addr.port(), ipv6 = addr.is_ipv6(), error = %e, "not listening for TCP");
}

impl Transport {
    /// Bind the endpoint and start listening and the connection manager. Must be called
    /// inside a tokio runtime. `pins` is the peer store's pin set (read on every handshake);
    /// the transport never changes it.
    pub async fn start(
        cfg: TransportConfig,
        identity: Arc<Identity>,
        pins: Arc<SharedPins>,
    ) -> Result<(Transport, mpsc::Receiver<TransportEvent>), StartError> {
        let scope = LocalScope::new(cfg.extra_local_prefixes.clone());
        scope.set_interface_source(cfg.interfaces.clone());
        scope.set_only_on_link(cfg.only_on_link);
        scope.refresh(bound_ip(&cfg.bind));
        let (socket, listening, bound) = bind_both(&cfg.bind, &scope, cfg.bind_hook.as_ref())?;
        let stats = Stats::default();
        let filter = make_filter(scope.clone(), cfg.datagram_filter.clone());
        let socket = FilteredSocket::new(socket, filter, stats.dropped_datagrams.clone())?;
        let session_cfg = quic_server(
            session_server_config(&identity, pins.clone())
                .map_err(|e| StartError::Tls(e.to_string()))?,
            &cfg,
        )?;
        let window_cfg = quic_server(
            window_server_config(&identity, pins.clone())
                .map_err(|e| StartError::Tls(e.to_string()))?,
            &cfg,
        )?;
        let udp = socket.clone();
        let endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            Some(session_cfg.udp.clone()),
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        let mux = TcpMux::new();
        let tcp = TcpSide {
            endpoint: mux.endpoint(Some(session_cfg.tcp.clone()))?,
            mux,
            listeners: Mutex::default(),
        };
        let (ev_tx, ev_rx) = mpsc::channel(cfg.event_capacity.max(16));
        let (int_tx, int_rx) = mpsc::channel(256);
        let shared = Arc::new(Shared {
            udp: Mutex::new(udp),
            tcp,
            udp_handshakes: Mutex::default(),
            int_tx: int_tx.clone(),
            auth: ServerAuth::new(pins.clone(), identity.public_key()),
            identity: identity.clone(),
            scope,
            stats,
            preauth: Mutex::new(PreAuth::new(cfg.preauth)),
            window: Mutex::new(None),
            pairing_live: Arc::new(AtomicUsize::new(0)),
            start: Instant::now(),
            bound: Mutex::new(bound),
            cfg: cfg.clone(),
            #[cfg(test)]
            handoff_gate: Mutex::new(None),
        });
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(accept_loop(endpoint.clone(), shared.clone()));
        tokio::spawn(tcp_quic_loop(shared.clone()));
        start_listening(&shared, listening);
        let mgr = Manager {
            local_id: identity.device_id(),
            identity,
            cfg: cfg.clone(),
            shared: shared.clone(),
            endpoint: endpoint.clone(),
            session_cfg,
            window_cfg,
            events: ev_tx,
            int_tx,
            ids: ConnIds::default(),
            rng: SplitMix::from_entropy(),
            peers: HashMap::new(),
            conns: HashMap::new(),
            outgoing: PerVia { udp: 0, tcp: 0 },
            inbound_ips: HashMap::new(),
            client_cfgs: HashMap::new(),
            window_id: 0,
            work: VecDeque::new(),
            local: cfg.local.clone(),
            keep_alive: cfg.keep_alive,
            next_housekeeping: Instant::now() + HOUSEKEEPING,
        };
        tokio::spawn(mgr.run(cmd_rx, int_rx));
        Ok((
            Transport {
                shared,
                endpoint,
                cmd: cmd_tx,
            },
            ev_rx,
        ))
    }

    fn send_cmd(&self, c: Command) {
        let _ = self.cmd.send(c);
    }

    /// The current local address (with the bound port: advertise this one).
    pub fn local_addr(&self) -> SocketAddr {
        self.shared
            .bound
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .local
    }

    /// The current bind result (local address, whether the per-install port is used).
    pub fn bound(&self) -> Bound {
        *self.shared.bound.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Rebind the endpoint to a new socket (03 §3.1: the Android endpoint rebinds when the
    /// Wi-Fi address changes). Connections continue on the new socket where the path allows;
    /// the backoff resets as on a network change. TCP connections (03 §3.9) end, and the peers dial
    /// again. The bind hook runs on the new sockets.
    pub fn rebind(&self, bind: BindConfig) -> std::io::Result<Bound> {
        let cfg = &self.shared.cfg;
        let (socket, listening, bound) =
            bind_both(&bind, &self.shared.scope, cfg.bind_hook.as_ref())?;
        self.shared.scope.refresh(bound_ip(&bind));
        let filter = make_filter(self.shared.scope.clone(), cfg.datagram_filter.clone());
        let socket =
            FilteredSocket::new(socket, filter, self.shared.stats.dropped_datagrams.clone())?;
        self.endpoint.rebind_abstract(socket.clone())?;
        *self.shared.udp.lock().unwrap_or_else(|p| p.into_inner()) = socket;
        // A TCP connection cannot move to the new address.
        self.shared.tcp.mux.close_all();
        start_listening(&self.shared, listening);
        *self.shared.bound.lock().unwrap_or_else(|p| p.into_inner()) = bound;
        self.send_cmd(Command::NetworkChanged);
        Ok(bound)
    }

    /// Add or update a peer (it must also be in the pin set). `caps`: what we advertise to it
    /// after applying our local grants (08 §8.2); `None` uses the configured defaults. A change
    /// on a live session sends `CapabilityUpdate`.
    pub fn set_peer(&self, pk: PublicKey, caps: Option<Vec<Capability>>) {
        self.send_cmd(Command::SetPeer { pk, caps });
    }

    /// Forget a peer and close every connection with it (the session with `code`, others with
    /// `NO_ERROR`). Remove its pin from the pin set first, or a new inbound connection
    /// re-creates it.
    pub fn remove_peer(&self, peer: DeviceId, code: CloseCode) {
        self.send_cmd(Command::RemovePeer { peer, code });
    }

    /// Unpair (02 §2.5): on a live session send `Unpair`, wait for its acknowledgement (at most
    /// 1 s), close with `UNPAIRED`; close every other connection with the peer; forget it.
    /// Remove the pin first.
    pub async fn unpair(&self, peer: DeviceId) {
        let (done, rx) = oneshot::channel();
        self.send_cmd(Command::Unpair { peer, done });
        let _ = rx.await;
    }

    /// The candidate addresses of `peer` (from discovery, cache, URI or manual entry; the
    /// caller merges them). Addresses that are not local scope are dropped, never dialed.
    /// `from_discovery`: a new address may reset the backoff (03 §3.4 rule 6).
    pub fn set_addresses(&self, peer: DeviceId, addrs: Vec<SocketAddr>, from_discovery: bool) {
        self.send_cmd(Command::SetAddresses {
            peer,
            addrs,
            from_discovery,
        });
    }

    /// Let `peer` skip the `hi` grace once (after pairing, 02 §2.4).
    pub fn skip_grace_once(&self, peer: DeviceId) {
        self.send_cmd(Command::SkipGrace(peer));
    }

    /// The local network changed: re-read interface prefixes, reset the backoff.
    pub fn network_changed(&self) {
        self.send_cmd(Command::NetworkChanged);
    }

    /// Change the keep-alive interval (03 §3.2: 25 s / 240 s), for live and future sessions.
    pub fn set_keep_alive(&self, interval: Duration) {
        self.send_cmd(Command::SetKeepAlive(interval));
    }

    /// Change the local `Hello` fields for future sessions (a new display name is announced
    /// on live sessions with `DeviceInfoUpdate` by the layer above).
    pub fn set_local_info(&self, info: LocalInfo) {
        self.send_cmd(Command::SetLocalInfo(info));
    }

    /// Change `extra_local_prefixes` (03 §3.1).
    pub fn set_extra_local_prefixes(&self, prefixes: Vec<nibble_crypto::IpPrefix>) {
        self.shared.scope.set_extra(prefixes);
    }

    async fn to_session<T>(
        &self,
        peer: DeviceId,
        make: impl FnOnce(oneshot::Sender<T>) -> ConnCmd,
        closed: T,
    ) -> T {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(Command::ToSession {
            peer,
            cmd: make(tx),
        });
        rx.await.unwrap_or(closed)
    }

    /// Send an envelope body on the session with `peer`; returns its `msg_id`. `Error`s are
    /// limited to 10/s per connection (excess: [`SendError::RateLimited`]). An `Error` whose
    /// `ref_msg_id` is a `ClipRequest` we received ends that request.
    pub async fn send(&self, peer: DeviceId, body: envelope::Body) -> Result<u64, SendError> {
        self.to_session(
            peer,
            |reply| ConnCmd::Send { body, reply },
            Err(SendError::Closed),
        )
        .await
    }

    /// Pull a representation (03 §3.7): sends `request` and waits for the `CLIP_PAYLOAD`
    /// stream; the outcome arrives as [`TransportEvent::PullFinished`]. At most 4 pulls per
    /// peer are outstanding; `transfer_id` must increase.
    pub async fn pull(
        &self,
        peer: DeviceId,
        request: ClipRequest,
        expect: PullExpect,
    ) -> Result<(), PullError> {
        self.to_session(
            peer,
            |reply| ConnCmd::Pull {
                request,
                expect,
                reply,
            },
            Err(PullError::Closed),
        )
        .await
    }

    /// Abandon a pull (`STOP_SENDING(CANCELLED)`); no result event follows.
    pub fn cancel_pull(&self, peer: DeviceId, transfer_id: u64) {
        self.send_cmd(Command::ToSession {
            peer,
            cmd: ConnCmd::CancelPull { transfer_id },
        });
    }

    /// Answer the peer's `ClipRequest` `transfer_id` with `data` on a `CLIP_PAYLOAD` stream.
    /// Each `(id, mime)` is served at most 3 times per session; beyond that the transport
    /// answers `Error{NOT_AVAILABLE}` itself and returns [`ServeError::Refused`].
    pub async fn serve_pull(
        &self,
        peer: DeviceId,
        transfer_id: u64,
        data: Bytes,
    ) -> Result<(), ServeError> {
        self.to_session(
            peer,
            |reply| ConnCmd::Serve {
                transfer_id,
                data,
                reply,
            },
            Err(ServeError::Closed),
        )
        .await
    }

    /// Ask for one file (11 §11.4): sends `request` and waits for the `FILE` stream, whose
    /// `size` bytes (the rest of the file from `request.offset` on) and hash arrive through
    /// `items`. The transfer stops when the receiver of `items` is dropped, and waits while it is
    /// full. Replaces a file pull that is still running. If the channel closes without `End` or
    /// `Failed`, the session ended.
    pub async fn pull_file(
        &self,
        peer: DeviceId,
        request: FileRequest,
        size: u64,
        items: mpsc::Sender<FileItem>,
    ) -> Result<(), PullError> {
        self.to_session(
            peer,
            |reply| ConnCmd::PullFile {
                request,
                size,
                items,
                reply,
            },
            Err(PullError::Closed),
        )
        .await
    }

    /// Answer the peer's `FileRequest` `transfer_id` on a `FILE` stream: `size` bytes, then
    /// [`FileItem::End`]. The stream is reset with `NOT_AVAILABLE` on [`FileItem::Failed`] and when
    /// `items` closes early. `items` closes from this end when the transfer has failed or a newer
    /// request replaced it.
    pub async fn serve_file(
        &self,
        peer: DeviceId,
        transfer_id: u64,
        size: u64,
        items: mpsc::Receiver<FileItem>,
    ) -> Result<(), ServeError> {
        self.to_session(
            peer,
            |reply| ConnCmd::ServeFile {
                transfer_id,
                size,
                items,
                reply,
            },
            Err(ServeError::Closed),
        )
        .await
    }

    /// List what the peer shares with us, or one folder of it (11 §11.10). The list is checked and
    /// bounded. Dropping the future ends the request.
    pub async fn list_shared(
        &self,
        peer: DeviceId,
        request: &FsRequest,
    ) -> Result<FsList, FsError> {
        let (conn, stall) = self.shared(peer).await?;
        fs::list(&conn, request, stall).await
    }

    /// Copy a file of `size` bytes that the peer shares (11 §11.11), from `request.offset` on. The
    /// bytes and the hash arrive through `items` while this runs, as for
    /// [`pull_file`](Self::pull_file). `Err`: nothing arrived. Dropping the future, or the receiver of
    /// `items`, ends the transfer.
    pub async fn read_shared(
        &self,
        peer: DeviceId,
        request: &FsRequest,
        size: u64,
        items: mpsc::Sender<FileItem>,
    ) -> Result<(), FsError> {
        let (conn, stall) = self.shared(peer).await?;
        fs::read(&conn, request, size, items, stall).await
    }

    /// The connection for a request to the peer's shared folders, if we may look.
    async fn shared(&self, peer: DeviceId) -> Result<(quinn::Connection, Duration), PullError> {
        self.to_session(
            peer,
            |reply| ConnCmd::Shared { reply },
            Err(PullError::Closed),
        )
        .await
    }

    /// Measure the RTT with `Ping`/`Pong`.
    pub async fn ping(&self, peer: DeviceId, wait: Duration) -> Result<Rtt, PingError> {
        match timeout(
            wait,
            self.to_session(
                peer,
                |reply| ConnCmd::Ping { reply },
                Err(PingError::Closed),
            ),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(PingError::Timeout),
        }
    }

    /// Close the session with `peer` with `code` (e.g. `NO_ERROR` when sync is disabled).
    pub fn close_session(&self, peer: DeviceId, code: CloseCode) {
        self.send_cmd(Command::ToSession {
            peer,
            cmd: ConnCmd::Close(code),
        });
    }

    /// The live sessions: `(peer, we dialed it)`.
    pub async fn sessions(&self) -> Vec<(DeviceId, bool)> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(Command::Sessions { reply });
        rx.await.unwrap_or_default()
    }

    /// Counters.
    pub fn stats(&self) -> StatsSnapshot {
        let s = &self.shared.stats;
        StatsSnapshot {
            dropped_datagrams: s.dropped_datagrams.load(Ordering::Relaxed),
            dropped_attempts: s.dropped_attempts.load(Ordering::Relaxed),
            retries: s.retries.load(Ordering::Relaxed),
            inbound_inflight: s.inbound_inflight.load(Ordering::Relaxed),
            handshake_timeouts: s.handshake_timeouts.load(Ordering::Relaxed),
            unauthorized: s.unauthorized.load(Ordering::Relaxed),
            pairing_refused: s.pairing_refused.load(Ordering::Relaxed),
            tcp_dialed: s.tcp_dialed.load(Ordering::Relaxed),
            tcp_accepted: s.tcp_accepted.load(Ordering::Relaxed),
            tcp_refused: s.tcp_refused.load(Ordering::Relaxed),
            tcp_open: self.shared.tcp.mux.links(),
        }
    }

    /// Open a pairing window (02 §2.2): the endpoint offers `nibble-pair/1` until the window is
    /// dropped. Opening another one ends this one.
    pub async fn open_pairing_window(&self) -> PairingWindow {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(Command::OpenWindow { reply });
        let (id, conns) = match rx.await {
            Ok(x) => x,
            Err(_) => (0, mpsc::channel(1).1),
        };
        let cmd = self.cmd.clone();
        PairingWindow {
            rx: conns,
            guard: WindowGuard {
                id,
                on_drop: Some(Box::new(move |id| {
                    let _ = cmd.send(Command::CloseWindow(id));
                })),
            },
        }
    }

    /// Dial `pk_r` for pairing at `addrs` (02 §2.3): only local-scope addresses, offering only
    /// `nibble-pair/1`, staggered by 250 ms, each handshake bounded by the deadline; the first
    /// to complete wins and the others are closed with `NO_ERROR`. An address that has not
    /// answered over UDP after `tcp_delay_ms` is also tried over TCP.
    pub async fn dial_pairing(
        &self,
        pk_r: PublicKey,
        addrs: &[SocketAddr],
    ) -> Result<PairingConn, PairDialError> {
        self.dial_for_pairing(Some(pk_r), addrs).await
    }

    /// As [`Transport::dial_pairing`], for pairing with a **code** (02 §2.7): whoever answers
    /// first is taken, with any key but our own. Nothing is known about it until the PAKE is done.
    /// The other dials end before anything was sent on them, so one call is one guess.
    pub async fn dial_pairing_code(
        &self,
        addrs: &[SocketAddr],
    ) -> Result<PairingConn, PairDialError> {
        self.dial_for_pairing(None, addrs).await
    }

    async fn dial_for_pairing(
        &self,
        expected: Option<PublicKey>,
        addrs: &[SocketAddr],
    ) -> Result<PairingConn, PairDialError> {
        let cfg = &self.shared.cfg;
        let addrs: Vec<SocketAddr> = addrs
            .iter()
            .copied()
            .filter(|a| self.shared.scope.contains(a.ip()))
            .collect();
        if addrs.is_empty() {
            return Err(PairDialError::NoLocalAddress);
        }
        let tls = match &expected {
            Some(pk_r) => pairing_client_config(&self.shared.identity, pk_r),
            None => code_client_config(&self.shared.identity),
        }
        .map_err(|_| PairDialError::OwnKey)?;
        let client = quic_client(tls, cfg).ok_or(PairDialError::Failed)?;
        let stagger = Duration::from_millis(cfg.dial.stagger_ms);
        let tcp_delay = Duration::from_millis(cfg.dial.tcp_delay_ms);
        let mut set = JoinSet::new();
        for (i, addr) in addrs.into_iter().enumerate() {
            let ep = self.endpoint.clone();
            let shared = self.shared.clone();
            let client = client.clone();
            set.spawn(async move {
                tokio::time::sleep(stagger * i as u32).await;
                let udp = dial_udp(&ep, client.udp, addr, shared.cfg.timeouts.handshake);
                tokio::pin!(udp);
                if let Ok(answered) = timeout(tcp_delay, &mut udp).await {
                    return answered;
                }
                let tcp = dial_tcp(&shared, client.tcp, addr);
                tokio::pin!(tcp);
                tokio::select! {
                    r = &mut udp => if r.is_ok() { r } else { tcp.await },
                    r = &mut tcp => if r.is_ok() { r } else { udp.await },
                }
            });
        }
        let mut wrong_key = false;
        while let Some(r) = set.join_next().await {
            match r {
                Ok(Ok((conn, carrier))) => {
                    // The others are aborted; a completed loser is dropped (NO_ERROR).
                    set.abort_all();
                    let peer = peer_public_key_from_identity(conn.peer_identity().as_deref())
                        .map_err(|_| PairDialError::Failed)?;
                    let own = self.shared.identity.public_key();
                    if expected.map_or(peer == own, |pk_r| peer != pk_r) {
                        conn.close(CloseCode::PairingFailed.varint(), b"");
                        return Err(PairDialError::WrongKey);
                    }
                    return PairingConn::new(conn, peer, PairRole::Initiator, None, carrier)
                        .map_err(|_| PairDialError::Failed);
                }
                Ok(Err(DialFail::WrongKey)) => wrong_key = true,
                _ => {}
            }
        }
        let _ = server_name();
        Err(if wrong_key && expected.is_none() {
            // The only key refused there is our own.
            PairDialError::OwnKey
        } else if wrong_key {
            PairDialError::WrongKey
        } else {
            PairDialError::Failed
        })
    }

    /// Close everything with `SHUTTING_DOWN` (03 §3.8) and stop.
    pub async fn shutdown(&self) {
        let udp = || {
            let udp = self.shared.udp.lock();
            udp.unwrap_or_else(|p| p.into_inner()).clone()
        };
        udp().closing();
        let (done, rx) = oneshot::channel();
        self.send_cmd(Command::Shutdown { done });
        let _ = rx.await;
        let tcp = &self.shared.tcp;
        tcp.listening(HashMap::new());
        for ep in [&self.endpoint, &tcp.endpoint] {
            ep.close(
                CloseCode::ShuttingDown.varint(),
                CloseCode::ShuttingDown.reason(),
            );
        }
        let _ = timeout(Duration::from_secs(1), async {
            tokio::join!(self.endpoint.wait_idle(), tcp.endpoint.wait_idle(), async {
                for ms in GOODBYE_AGAIN_MS {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    if !udp().repeat() {
                        break;
                    }
                }
            })
        })
        .await;
        tcp.mux.close_all();
        udp().release();
    }
}

fn classify_dial_error(e: &ConnectionError) -> DialFail {
    match e {
        ConnectionError::TransportError(t) if u64::from(t.code) == TLS_BAD_CERTIFICATE => {
            DialFail::WrongKey
        }
        _ => DialFail::Other,
    }
}

fn negotiated_alpn(conn: &Connection) -> Option<Vec<u8>> {
    conn.handshake_data()
        .and_then(|h| h.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|h| h.protocol)
}

type Dialed = Result<(Connection, Option<Carrier>), DialFail>;

async fn dial_udp(
    ep: &Endpoint,
    client: quinn::ClientConfig,
    addr: SocketAddr,
    deadline: Duration,
) -> Dialed {
    let connecting = ep
        .connect_with(client, addr, SERVER_NAME)
        .map_err(|_| DialFail::Other)?;
    match timeout(deadline, connecting).await {
        Ok(Ok(c)) => Ok((c, None)),
        Ok(Err(e)) => Err(classify_dial_error(&e)),
        Err(_) => Err(DialFail::Timeout),
    }
}

/// Dial `addr` over TCP (03 §3.9): one deadline for the TCP connection and the handshake on it.
async fn dial_tcp(shared: &Shared, client: quinn::ClientConfig, addr: SocketAddr) -> Dialed {
    let local = shared
        .bound
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .local
        .ip();
    let local = (!local.is_unspecified()).then_some(local);
    shared.stats.tcp_dialed.fetch_add(1, Ordering::Relaxed);
    let dial = async {
        let guard = shared
            .tcp
            .mux
            .connect(addr, local, shared.cfg.bind_hook.as_ref())
            .await
            .map_err(|_| DialFail::Other)?;
        let link = guard.link().clone();
        let connecting = shared
            .tcp
            .endpoint
            .connect_with(client, link.key(), SERVER_NAME)
            .map_err(|_| DialFail::Other)?;
        tokio::select! {
            r = connecting => match r {
                Ok(c) => {
                    let carrier = Carrier::new(guard, &c);
                    Ok((c, Some(carrier)))
                }
                Err(e) => Err(classify_dial_error(&e)),
            },
            () = link.broken() => Err(DialFail::Other),
        }
    };
    timeout(shared.cfg.timeouts.handshake, dial)
        .await
        .unwrap_or(Err(DialFail::Timeout))
}

fn start_listening(shared: &Arc<Shared>, listening: Listening) {
    let run = |l| tokio::spawn(tcp_accept_loop(l, shared.clone())).abort_handle();
    let all = listening.into_iter().map(|(a, l)| (a, l.map(run)));
    shared.tcp.listening(all.collect());
}

/// The addresses of the chosen interfaces may have changed: listen on the new ones, and no longer
/// on those that are gone. One that could not be bound is tried again, and reported once.
fn follow_chosen_addrs(shared: &Arc<Shared>) {
    let udp = shared.bound.lock().unwrap_or_else(|p| p.into_inner()).local;
    let Some(wanted) = chosen_tcp_addrs(&shared.scope, udp) else {
        return;
    };
    let mut all = shared
        .tcp
        .listeners
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    all.retain(|a, l| {
        let keep = wanted.contains(a);
        if !keep && let Some(l) = l {
            l.abort();
        }
        keep
    });
    for a in wanted {
        if matches!(all.get(&a), Some(Some(_))) {
            continue;
        }
        let run = |l| tokio::spawn(tcp_accept_loop(l, shared.clone())).abort_handle();
        let l = tcp::listen(a, shared.cfg.bind_hook.as_ref())
            .inspect_err(|e| {
                if !all.contains_key(&a) {
                    warn_not_listening(a, e);
                }
            })
            .ok()
            .map(run);
        all.insert(a, l);
    }
    let tcp = all.is_empty() || all.values().any(Option::is_some);
    drop(all);
    shared.bound.lock().unwrap_or_else(|p| p.into_inner()).tcp = tcp;
}

/// Accept TCP connections: the pre-auth rules first, then one task per connection. Never waits for
/// a peer.
async fn tcp_accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let (stream, remote) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                // One that is gone already, or no descriptors left: do not spin on the latter.
                tracing::debug!(error = %e, "accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let remote = real_addr(remote);
        let local = shared.scope.contains(remote.ip())
            && shared.cfg.tcp_filter.as_ref().is_none_or(|f| f(remote));
        let admission = shared
            .preauth
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admit_tcp(remote.ip(), local, shared.ms(), |key| {
                shared.evict_udp_handshake(key)
            });
        let key = match admission {
            Admission::Accept(key) => key,
            other => {
                tracing::debug!(%remote, ?other, "closed inbound TCP connection");
                shared.stats.tcp_refused.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        shared.stats.tcp_accepted.fetch_add(1, Ordering::Relaxed);
        shared
            .stats
            .inbound_inflight
            .fetch_add(1, Ordering::Relaxed);
        tokio::spawn(inbound_link(stream, remote, key, shared.clone()));
    }
}

/// One accepted TCP connection. It holds its pre-auth place until a QUIC handshake on it is done or
/// it ends, and it has as long as a handshake for that.
async fn inbound_link(stream: TcpStream, remote: SocketAddr, key: SourceKey, shared: Arc<Shared>) {
    let _ = shared
        .int_tx
        .send(Internal::InboundStarted(remote.ip()))
        .await;
    let link = shared.tcp.mux.attach(stream, remote, true);
    let mut run = None;
    if let Some((link, r)) = link {
        let mut r = Box::pin(r);
        let waited = timeout(shared.cfg.timeouts.handshake, async {
            tokio::select! {
                () = &mut r => false,
                () = link.authenticated() => true,
            }
        })
        .await;
        match waited {
            Ok(true) => run = Some(r),
            Ok(false) => {}
            Err(_) => {
                shared
                    .stats
                    .handshake_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                tracing::debug!(%remote, "inbound TCP connection: handshake deadline");
            }
        }
    }
    shared
        .preauth
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .release_tcp(key);
    shared
        .stats
        .inbound_inflight
        .fetch_sub(1, Ordering::Relaxed);
    let _ = shared
        .int_tx
        .send(Internal::InboundEnded(remote.ip()))
        .await;
    if let Some(run) = run {
        run.await;
    }
}

/// QUIC connections that arrive on TCP connections. The pre-auth rules were applied to the TCP
/// connection; here each of them gets one QUIC connection.
async fn tcp_quic_loop(shared: Arc<Shared>) {
    while let Some(incoming) = shared.tcp.endpoint.accept().await {
        let Some(guard) = shared.tcp.mux.claim(incoming.remote_address()) else {
            shared
                .stats
                .dropped_attempts
                .fetch_add(1, Ordering::Relaxed);
            incoming.ignore();
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let remote = real_addr(incoming.remote_address());
            let link = guard.link().clone();
            let r = tokio::select! {
                r = handshake(incoming, &shared) => r,
                // Its end is the deadline here.
                () = link.broken() => Err(None),
            };
            match r {
                Ok(conn) => {
                    link.set_authenticated();
                    let carrier = Carrier::new(guard, &conn);
                    authorize(conn, Some(carrier), &shared).await;
                }
                Err(kind) => shared.report_pin_failure(remote, kind).await,
            }
        });
    }
}

impl Shared {
    /// Stop the oldest UDP handshake of this source; its place in [`PreAuth`] is the caller's now.
    fn evict_udp_handshake(&self, key: SourceKey) -> bool {
        let mut all = self
            .udp_handshakes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(i) = all.iter().position(|(k, _)| *k == key) else {
            return false;
        };
        all.remove(i).1.notify_one();
        true
    }

    /// A UDP handshake ended: give its place back, unless it was evicted.
    fn release_udp_handshake(&self, key: SourceKey, id: &Arc<Notify>) {
        let mut all = self
            .udp_handshakes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(i) = all.iter().position(|(_, n)| Arc::ptr_eq(n, id)) else {
            return;
        };
        all.remove(i);
        // `evict_udp_handshake` runs under the `preauth` lock: never take both here.
        drop(all);
        self.preauth
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .release(key);
    }

    async fn report_pin_failure(&self, remote: SocketAddr, kind: Option<PinFailure>) {
        if let Some(kind) = kind {
            let _ = self
                .int_tx
                .send(Internal::PinFailure {
                    peer: None,
                    remote,
                    kind,
                })
                .await;
        }
    }
}

async fn accept_loop(endpoint: Endpoint, shared: Arc<Shared>) {
    while let Some(incoming) = endpoint.accept().await {
        let remote = incoming.remote_address();
        let local = shared.scope.contains(remote.ip())
            && shared
                .cfg
                .datagram_filter
                .as_ref()
                .is_none_or(|f| f(remote));
        let admission = shared
            .preauth
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admit(
                remote.ip(),
                local,
                incoming.remote_address_validated(),
                incoming.may_retry(),
                shared.ms(),
            );
        match admission {
            Admission::Drop(reason) => {
                tracing::debug!(%remote, ?reason, "dropped inbound attempt");
                shared
                    .stats
                    .dropped_attempts
                    .fetch_add(1, Ordering::Relaxed);
                incoming.ignore();
            }
            Admission::Retry => {
                shared.stats.retries.fetch_add(1, Ordering::Relaxed);
                if incoming.retry().is_err() {
                    shared
                        .stats
                        .dropped_attempts
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Admission::Accept(key) => {
                shared
                    .stats
                    .inbound_inflight
                    .fetch_add(1, Ordering::Relaxed);
                let shared = shared.clone();
                let evicted = Arc::new(Notify::new());
                shared
                    .udp_handshakes
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((key, evicted.clone()));
                tokio::spawn(async move {
                    let tx = &shared.int_tx;
                    let _ = tx.send(Internal::InboundStarted(remote.ip())).await;
                    let r = tokio::select! {
                        r = handshake(incoming, &shared) => r,
                        () = evicted.notified() => Err(None),
                    };
                    shared.release_udp_handshake(key, &evicted);
                    shared
                        .stats
                        .inbound_inflight
                        .fetch_sub(1, Ordering::Relaxed);
                    let _ = tx.send(Internal::InboundEnded(remote.ip())).await;
                    match r {
                        Ok(conn) => authorize(conn, None, &shared).await,
                        Err(kind) => shared.report_pin_failure(remote, kind).await,
                    }
                });
            }
        }
    }
}

/// The inbound handshake with its deadline (07 §7.3). `Err(Some)` for a pin failure.
async fn handshake(incoming: Incoming, shared: &Shared) -> Result<Connection, Option<PinFailure>> {
    let remote = real_addr(incoming.remote_address());
    let connecting = incoming.accept().map_err(|_| None)?;
    match timeout(shared.cfg.timeouts.handshake, connecting).await {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(ConnectionError::TransportError(t))) if u64::from(t.code) == TLS_BAD_CERTIFICATE => {
            tracing::info!(%remote, "inbound handshake failed: unknown key");
            Err(Some(PinFailure::UnknownClient))
        }
        Ok(Err(e)) => {
            tracing::debug!(%remote, error = %e, "inbound handshake failed");
            Err(None)
        }
        Err(_) => {
            // Abandoned: dropping the handshake frees its state.
            shared
                .stats
                .handshake_timeouts
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(%remote, "inbound handshake deadline");
            Err(None)
        }
    }
}

/// 03 §3.3 "Both ALPNs at once": check the negotiated ALPN's rule right after the handshake,
/// before accepting any stream. Session connections go to the manager, pairing connections to
/// the open window.
async fn authorize(conn: Connection, carrier: Option<Carrier>, shared: &Shared) {
    let done = Instant::now();
    let alpn = negotiated_alpn(&conn).unwrap_or_default();
    let peer = match peer_public_key_from_identity(conn.peer_identity().as_deref()) {
        Ok(pk) => pk,
        Err(_) => {
            shared.stats.unauthorized.fetch_add(1, Ordering::Relaxed);
            conn.close(
                CloseCode::ProtocolViolation.varint(),
                CloseCode::ProtocolViolation.reason(),
            );
            return;
        }
    };
    match shared.auth.authorize(&alpn, &peer) {
        Ok(Authorized::Session) => {
            #[cfg(test)]
            tests::HandoffGate::pass(shared).await;
            let _ = shared
                .int_tx
                .send(Internal::Inbound {
                    conn,
                    carrier,
                    peer,
                    done,
                })
                .await;
        }
        Ok(Authorized::Pairing) => {
            let sender = shared
                .window
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map(|w| w.tx.clone());
            let slot = PairSlot::try_take(&shared.pairing_live, shared.cfg.max_pairing_connections);
            match (sender, slot) {
                (Some(sender), Some(slot)) => {
                    let role = PairRole::Responder;
                    match PairingConn::new(conn.clone(), peer, role, Some(slot), carrier) {
                        Ok(pc) => {
                            if let Err(e) = sender.try_send(pc) {
                                shared.stats.pairing_refused.fetch_add(1, Ordering::Relaxed);
                                drop(e);
                                conn.close(
                                    CloseCode::PairingFailed.varint(),
                                    CloseCode::PairingFailed.reason(),
                                );
                            }
                        }
                        Err(_) => conn.close(
                            CloseCode::PairingFailed.varint(),
                            CloseCode::PairingFailed.reason(),
                        ),
                    }
                }
                _ => {
                    shared.stats.pairing_refused.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(peer = %peer.device_id(), "pairing connection refused");
                    conn.close(
                        CloseCode::PairingFailed.varint(),
                        CloseCode::PairingFailed.reason(),
                    );
                }
            }
        }
        Err(_) => {
            shared.stats.unauthorized.fetch_add(1, Ordering::Relaxed);
            tracing::info!(peer = %peer.device_id(), remote = %real_addr(conn.remote_address()), "client not authorized for its ALPN");
            conn.close(
                CloseCode::ProtocolViolation.varint(),
                CloseCode::ProtocolViolation.reason(),
            );
        }
    }
}

const HOUSEKEEPING: Duration = Duration::from_secs(30);

struct PeerState {
    pk: PublicKey,
    caps: Option<Vec<Capability>>,
    link: PeerLink,
}

struct ConnEntry {
    peer: DeviceId,
    via: Via,
    tx: Option<mpsc::UnboundedSender<ConnCmd>>,
    dial: Option<AbortHandle>,
    info: Option<Box<SessionInfo>>,
    end: Option<SessionEnd>,
    remote: Option<SocketAddr>,
}

struct Manager {
    identity: Arc<Identity>,
    local_id: DeviceId,
    cfg: TransportConfig,
    shared: Arc<Shared>,
    endpoint: Endpoint,
    session_cfg: PerVia<quinn::ServerConfig>,
    window_cfg: PerVia<quinn::ServerConfig>,
    events: mpsc::Sender<TransportEvent>,
    int_tx: mpsc::Sender<Internal>,
    ids: ConnIds,
    rng: SplitMix,
    peers: HashMap<DeviceId, PeerState>,
    conns: HashMap<ConnId, ConnEntry>,
    /// Outgoing handshakes in flight.
    outgoing: PerVia<usize>,
    inbound_ips: HashMap<IpAddr, usize>,
    client_cfgs: HashMap<DeviceId, PerVia<quinn::ClientConfig>>,
    window_id: u64,
    work: VecDeque<(DeviceId, Action)>,
    local: LocalInfo,
    keep_alive: Duration,
    next_housekeeping: Instant,
}

impl Manager {
    async fn run(
        mut self,
        mut cmds: mpsc::UnboundedReceiver<Command>,
        mut internal: mpsc::Receiver<Internal>,
    ) {
        loop {
            let wake = self.next_wakeup();
            tokio::select! {
                c = cmds.recv() => match c {
                    Some(Command::Shutdown { done }) => {
                        for e in self.conns.values() {
                            if let Some(tx) = &e.tx {
                                let _ = tx.send(ConnCmd::Close(CloseCode::ShuttingDown));
                            }
                            if let Some(d) = &e.dial {
                                d.abort();
                            }
                        }
                        // They know how to close while sending; the endpoint's close does not.
                        let _ = timeout(Duration::from_millis(250), async {
                            for tx in self.conns.values().filter_map(|e| e.tx.as_ref()) {
                                tx.closed().await;
                            }
                        })
                        .await;
                        let _ = done.send(());
                        return;
                    }
                    Some(c) => self.on_command(c).await,
                    None => return,
                },
                i = internal.recv() => match i {
                    Some(i) => self.on_internal(i).await,
                    None => return,
                },
                _ = sleep_until(wake) => self.on_tick().await,
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.shared.ms()
    }

    fn next_wakeup(&self) -> Instant {
        let mut at = self.next_housekeeping;
        for p in self.peers.values() {
            if let Some(ms) = p.link.next_wakeup() {
                at = at.min(self.shared.start + Duration::from_millis(ms));
            }
        }
        at
    }

    /// Run `f` on a peer's link and execute the actions.
    async fn with_link(
        &mut self,
        peer: DeviceId,
        f: impl FnOnce(&mut PeerLink, &mut Ctx<'_>) -> Vec<Action>,
    ) {
        let now_ms = self.now_ms();
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        let actions = {
            let mut ctx = Ctx {
                now_ms,
                rng: &mut self.rng,
                ids: &mut self.ids,
            };
            f(&mut p.link, &mut ctx)
        };
        self.work.extend(actions.into_iter().map(|a| (peer, a)));
        self.drain().await;
    }

    async fn drain(&mut self) {
        while let Some((peer, a)) = self.work.pop_front() {
            self.execute(peer, a).await;
        }
    }

    async fn emit(&self, ev: TransportEvent) {
        let _ = self.events.send(ev).await;
    }

    fn ensure_peer(&mut self, pk: PublicKey) -> DeviceId {
        let id = pk.device_id();
        let local = self.local_id;
        let timing = self.cfg.dial;
        let cap_ms = u64::try_from(self.cfg.timeouts.handshake.as_millis()).unwrap_or(u64::MAX);
        self.peers.entry(id).or_insert_with(|| PeerState {
            pk,
            caps: None,
            link: PeerLink::new(local < id, timing).with_inbound_defer_cap(cap_ms),
        });
        id
    }

    fn set_server_config(&self, cfg: &PerVia<quinn::ServerConfig>) {
        self.endpoint.set_server_config(Some(cfg.udp.clone()));
        let tcp = &self.shared.tcp.endpoint;
        tcp.set_server_config(Some(cfg.tcp.clone()));
    }

    fn outgoing(&mut self, via: Via) -> &mut usize {
        match via {
            Via::Udp => &mut self.outgoing.udp,
            Via::Tcp => &mut self.outgoing.tcp,
        }
    }

    fn dial_ended(&mut self, via: Via) {
        let n = self.outgoing(via);
        *n = n.saturating_sub(1);
    }

    fn client_cfg(&mut self, peer: DeviceId) -> Option<PerVia<quinn::ClientConfig>> {
        if let Some(c) = self.client_cfgs.get(&peer) {
            return Some(c.clone());
        }
        let pk = self.peers.get(&peer)?.pk;
        let tls = session_client_config(&self.identity, &pk).ok()?;
        let c = quic_client(tls, &self.cfg)?;
        self.client_cfgs.insert(peer, c.clone());
        Some(c)
    }

    fn hello_for(&self, peer: DeviceId) -> Hello {
        let caps = self
            .peers
            .get(&peer)
            .and_then(|p| p.caps.clone())
            .unwrap_or_else(|| self.cfg.default_caps.clone());
        Hello {
            proto_minor: self.cfg.proto_minor,
            app_version: self.local.app_version.clone(),
            display_name: self.local.display_name.clone(),
            kind: self.local.kind as i32,
            caps,
            limits: Some(self.local.limits),
        }
    }

    fn spawn_session(
        &mut self,
        conn_id: ConnId,
        conn: Connection,
        carrier: Option<Carrier>,
        peer: PublicKey,
        we_dialed: bool,
        done: Instant,
    ) -> mpsc::UnboundedSender<ConnCmd> {
        let (tx, rx) = mpsc::unbounded_channel();
        let setup = SessionSetup {
            conn_id,
            conn,
            carrier,
            peer,
            we_dialed,
            hello: self.hello_for(peer.device_id()),
            min_proto_minor: self.cfg.min_proto_minor,
            timeouts: self.cfg.timeouts,
            keep_alive: self.keep_alive,
            handshake_done: done,
        };
        tokio::spawn(session::run(setup, rx, self.int_tx.clone()));
        tx
    }

    async fn execute(&mut self, peer: DeviceId, a: Action) {
        match a {
            Action::Dial { conn, addr, via } => self.dial(peer, conn, addr, via),
            Action::SendHello { conn } => {
                if let Some(tx) = self.conns.get(&conn).and_then(|e| e.tx.as_ref()) {
                    let _ = tx.send(ConnCmd::StartSession);
                }
            }
            Action::CloseDuplicate { conn } => {
                if let Some(e) = self.conns.remove(&conn) {
                    if let Some(tx) = &e.tx {
                        let _ = tx.send(ConnCmd::Close(CloseCode::DuplicateConnection));
                    }
                    if let Some(d) = e.dial {
                        d.abort();
                        self.dial_ended(e.via);
                    }
                }
            }
            Action::Probe { conn } => {
                if let Some(tx) = self.conns.get(&conn).and_then(|e| e.tx.as_ref()) {
                    let _ = tx.send(ConnCmd::Probe);
                }
            }
            Action::SessionUp { conn } => {
                if let Some(info) = self.conns.get(&conn).and_then(|e| e.info.clone()) {
                    tracing::info!(%peer, conn, we_dialed = info.we_dialed, via = %info.via, "session up");
                    self.emit(TransportEvent::SessionUp(info)).await;
                }
            }
            Action::SessionDown { conn, reason } => {
                let reason = match reason {
                    DownReason::Replaced => SessionEnd::Replaced,
                    DownReason::Ended(_) => self
                        .conns
                        .get(&conn)
                        .and_then(|e| e.end)
                        .unwrap_or(SessionEnd::Error),
                };
                tracing::info!(%peer, conn, ?reason, "session down");
                self.emit(TransportEvent::SessionDown { peer, reason })
                    .await;
                self.conns.remove(&conn);
            }
        }
    }

    fn dial(&mut self, peer: DeviceId, conn: ConnId, addr: SocketAddr, via: Via) {
        let cfg = self.client_cfg(peer);
        let ok = self.shared.scope.contains(addr.ip())
            && *self.outgoing(via) < self.cfg.max_outgoing_handshakes;
        let (Some(client), true) = (cfg, ok) else {
            self.fail_attempt(peer, conn);
            return;
        };
        *self.outgoing(via) += 1;
        let deadline = self.cfg.timeouts.handshake;
        let tx = self.int_tx.clone();
        let endpoint = self.endpoint.clone();
        let shared = self.shared.clone();
        let task = tokio::spawn(async move {
            let result = match via {
                Via::Udp => dial_udp(&endpoint, client.udp, addr, deadline).await,
                Via::Tcp => dial_tcp(&shared, client.tcp, addr).await,
            };
            let _ = tx.send(Internal::DialDone { conn, result }).await;
        });
        self.conns.insert(
            conn,
            ConnEntry {
                peer,
                via,
                tx: None,
                dial: Some(task.abort_handle()),
                info: None,
                end: None,
                remote: Some(addr),
            },
        );
    }

    /// An attempt that could not start fails at once (its actions join the work queue).
    fn fail_attempt(&mut self, peer: DeviceId, conn: ConnId) {
        let now_ms = self.now_ms();
        if let Some(p) = self.peers.get_mut(&peer) {
            let mut ctx = Ctx {
                now_ms,
                rng: &mut self.rng,
                ids: &mut self.ids,
            };
            let actions = p.link.attempt_not_started(conn, &mut ctx);
            self.work.extend(actions.into_iter().map(|a| (peer, a)));
        }
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        if now >= self.next_housekeeping {
            self.next_housekeeping = now + HOUSEKEEPING;
            let bound = *self.shared.bound.lock().unwrap_or_else(|p| p.into_inner());
            let ip = (!bound.local.ip().is_unspecified()).then_some(bound.local.ip());
            self.shared.scope.refresh(ip);
            follow_chosen_addrs(&self.shared);
            let ms = self.now_ms();
            self.shared
                .preauth
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .gc(ms);
        }
        let peers: Vec<DeviceId> = self.peers.keys().copied().collect();
        for p in peers {
            self.with_link(p, |l, c| l.tick(c)).await;
        }
    }

    async fn on_command(&mut self, c: Command) {
        match c {
            Command::SetPeer { pk, caps } => {
                let id = self.ensure_peer(pk);
                let p = self.peers.get_mut(&id).expect("ensured");
                let changed = p.caps != caps;
                p.caps = caps;
                if changed {
                    // Also to connections that are not the session yet: their Hello may be out.
                    let caps = self.hello_for(id).caps;
                    for tx in self
                        .conns
                        .values()
                        .filter(|e| e.peer == id)
                        .filter_map(|e| e.tx.as_ref())
                    {
                        let _ = tx.send(ConnCmd::UpdateCaps(caps.clone()));
                    }
                }
            }
            Command::RemovePeer { peer, code } => self.remove_peer(peer, code, None).await,
            Command::Unpair { peer, done } => {
                self.remove_peer(peer, CloseCode::Unpaired, Some(done))
                    .await
            }
            Command::SetAddresses {
                peer,
                addrs,
                from_discovery,
            } => {
                let scope = self.shared.scope.clone();
                let addrs: Vec<SocketAddr> = addrs
                    .into_iter()
                    .filter(|a| {
                        let ok = scope.contains(a.ip()) && a.port() != 0;
                        if !ok {
                            tracing::debug!(%peer, addr = %a, "ignoring non-local address");
                        }
                        ok
                    })
                    .collect();
                self.with_link(peer, |l, c| l.set_addresses(&addrs, from_discovery, c))
                    .await;
                self.update_inbound_flag(peer).await;
            }
            Command::SkipGrace(peer) => self.with_link(peer, |l, c| l.skip_grace_once(c)).await,
            Command::NetworkChanged => {
                let bound = *self.shared.bound.lock().unwrap_or_else(|p| p.into_inner());
                let ip = (!bound.local.ip().is_unspecified()).then_some(bound.local.ip());
                self.shared.scope.refresh(ip);
                follow_chosen_addrs(&self.shared);
                let peers: Vec<DeviceId> = self.peers.keys().copied().collect();
                for p in peers {
                    self.with_link(p, |l, c| l.network_changed(c)).await;
                }
            }
            Command::SetKeepAlive(d) => {
                self.keep_alive = d;
                for e in self.conns.values() {
                    if let Some(tx) = &e.tx {
                        let _ = tx.send(ConnCmd::SetKeepAlive(d));
                    }
                }
            }
            Command::SetLocalInfo(info) => self.local = info,
            Command::ToSession { peer, cmd } => {
                let tx = self
                    .peers
                    .get(&peer)
                    .and_then(|p| p.link.session())
                    .and_then(|c| self.conns.get(&c))
                    .and_then(|e| e.tx.clone());
                match tx {
                    Some(tx) => {
                        if let Err(e) = tx.send(cmd) {
                            no_session(e.0);
                        }
                    }
                    None => no_session(cmd),
                }
            }
            Command::OpenWindow { reply } => {
                self.window_id += 1;
                let id = self.window_id;
                let (tx, rx) = mpsc::channel(4);
                *self.shared.window.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(Window { id, tx });
                self.set_server_config(&self.window_cfg);
                let _ = reply.send((id, rx));
            }
            Command::CloseWindow(id) => {
                let mut w = self.shared.window.lock().unwrap_or_else(|p| p.into_inner());
                if w.as_ref().is_some_and(|w| w.id == id) {
                    *w = None;
                    self.set_server_config(&self.session_cfg);
                }
            }
            Command::Sessions { reply } => {
                let mut out = Vec::new();
                for (id, p) in &self.peers {
                    if let Some(c) = p.link.session()
                        && let Some(info) = self.conns.get(&c).and_then(|e| e.info.as_ref())
                    {
                        out.push((*id, info.we_dialed));
                    }
                }
                let _ = reply.send(out);
            }
            Command::Shutdown { .. } => unreachable!("handled in run"),
            #[cfg(test)]
            Command::HasPeer { peer, reply } => {
                let _ = reply.send(self.peers.contains_key(&peer));
            }
        }
    }

    /// Forget `peer` and close its connections. A live session ends with
    /// `SessionDown{LocalClosed(code)}` (its later close is not reported again).
    async fn remove_peer(
        &mut self,
        peer: DeviceId,
        code: CloseCode,
        done: Option<oneshot::Sender<()>>,
    ) {
        let session = self.peers.remove(&peer).and_then(|p| p.link.session());
        self.client_cfgs.remove(&peer);
        let ids: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, e)| e.peer == peer)
            .map(|(id, _)| *id)
            .collect();
        let mut done = done;
        for id in ids {
            let e = self.conns.remove(&id).expect("listed");
            if let Some(d) = e.dial {
                d.abort();
                self.dial_ended(e.via);
            }
            let Some(tx) = e.tx else { continue };
            if Some(id) == session && code == CloseCode::Unpaired {
                let (dtx, drx) = oneshot::channel();
                let _ = tx.send(ConnCmd::Unpair { done: dtx });
                if let Some(done) = done.take() {
                    tokio::spawn(async move {
                        let _ = drx.await;
                        let _ = done.send(());
                    });
                }
            } else if Some(id) == session {
                let _ = tx.send(ConnCmd::Close(code));
            } else {
                let _ = tx.send(ConnCmd::Close(if code == CloseCode::Unpaired {
                    CloseCode::Unpaired
                } else {
                    CloseCode::NoError
                }));
            }
        }
        if let Some(done) = done {
            let _ = done.send(());
        }
        if session.is_some() {
            tracing::info!(%peer, ?code, "session down: peer removed");
            self.emit(TransportEvent::SessionDown {
                peer,
                reason: SessionEnd::LocalClosed(code),
            })
            .await;
        }
    }

    async fn update_inbound_flag(&mut self, peer: DeviceId) {
        let Some(p) = self.peers.get(&peer) else {
            return;
        };
        let ips: HashSet<IpAddr> = p
            .link
            .candidates()
            .iter()
            .map(|a| a.ip().to_canonical())
            .collect();
        let pending = ips
            .iter()
            .any(|ip| self.inbound_ips.get(ip).copied().unwrap_or(0) > 0);
        self.with_link(peer, |l, c| l.set_inbound_handshake(pending, c))
            .await;
    }

    async fn inbound_ip_changed(&mut self, ip: IpAddr) {
        let peers: Vec<DeviceId> = self
            .peers
            .iter()
            .filter(|(_, p)| {
                p.link
                    .candidates()
                    .iter()
                    .any(|a| a.ip().to_canonical() == ip)
            })
            .map(|(id, _)| *id)
            .collect();
        for p in peers {
            self.update_inbound_flag(p).await;
        }
    }

    async fn on_internal(&mut self, i: Internal) {
        match i {
            Internal::InboundStarted(ip) => {
                let ip = ip.to_canonical();
                *self.inbound_ips.entry(ip).or_insert(0) += 1;
                self.inbound_ip_changed(ip).await;
            }
            Internal::InboundEnded(ip) => {
                let ip = ip.to_canonical();
                if let Some(n) = self.inbound_ips.get_mut(&ip) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        self.inbound_ips.remove(&ip);
                    }
                }
                self.inbound_ip_changed(ip).await;
            }
            Internal::PinFailure { peer, remote, kind } => {
                self.emit(TransportEvent::PinFailure { peer, remote, kind })
                    .await;
            }
            Internal::Inbound {
                conn,
                carrier,
                peer,
                done,
            } => {
                // SR2-03: the peer may have been removed between the authorization in the
                // accept task and this handoff; check the pin set again before any state.
                if self.shared.auth.authorize(ALPN_SESSION_V1, &peer).is_err() {
                    self.shared
                        .stats
                        .unauthorized
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!(peer = %peer.device_id(), "peer no longer pinned at handoff; closing");
                    conn.close(CloseCode::NoError.varint(), CloseCode::NoError.reason());
                    return;
                }
                let authenticated = self.conns.values().filter(|e| e.tx.is_some()).count();
                if authenticated >= self.cfg.max_connections {
                    tracing::info!(peer = %peer.device_id(), "connection limit reached; closing");
                    conn.close(CloseCode::NoError.varint(), b"");
                    return;
                }
                let id = self.ensure_peer(peer);
                let conn_id = self.ids.next_id();
                let remote = real_addr(conn.remote_address());
                let via = if carrier.is_some() {
                    Via::Tcp
                } else {
                    Via::Udp
                };
                let tx = self.spawn_session(conn_id, conn, carrier, peer, false, done);
                self.conns.insert(
                    conn_id,
                    ConnEntry {
                        peer: id,
                        via,
                        tx: Some(tx),
                        dial: None,
                        info: None,
                        end: None,
                        remote: Some(remote),
                    },
                );
                self.with_link(id, |l, c| l.inbound_authenticated(conn_id, via, c))
                    .await;
            }
            Internal::DialDone { conn, result } => {
                let Some(entry) = self.conns.get_mut(&conn) else {
                    // Abandoned while connecting.
                    if let Ok((c, _carrier)) = result {
                        c.close(
                            CloseCode::DuplicateConnection.varint(),
                            CloseCode::DuplicateConnection.reason(),
                        );
                    }
                    return;
                };
                entry.dial = None;
                let (peer, remote, via) = (entry.peer, entry.remote, entry.via);
                self.dial_ended(via);
                match result {
                    Ok((c, carrier)) => {
                        let Some(pk) = self.peers.get(&peer).map(|p| p.pk) else {
                            c.close(CloseCode::NoError.varint(), b"");
                            self.conns.remove(&conn);
                            return;
                        };
                        // The verifier pinned the key; check again (identity comes from TLS).
                        let got = peer_public_key_from_identity(c.peer_identity().as_deref());
                        if got.as_ref().ok() != Some(&pk) {
                            c.close(CloseCode::ProtocolViolation.varint(), b"");
                            self.conns.remove(&conn);
                            self.with_link(peer, |l, ctx| l.attempt_failed(conn, ctx))
                                .await;
                            return;
                        }
                        let tx = self.spawn_session(conn, c, carrier, pk, true, Instant::now());
                        if let Some(e) = self.conns.get_mut(&conn) {
                            e.tx = Some(tx);
                        }
                        self.with_link(peer, |l, ctx| l.attempt_connected(conn, ctx))
                            .await;
                    }
                    Err(f) => {
                        self.conns.remove(&conn);
                        if let (DialFail::WrongKey, Some(remote)) = (f, remote) {
                            tracing::info!(%peer, %remote, "dialed address answered with another key");
                            self.emit(TransportEvent::PinFailure {
                                peer: Some(peer),
                                remote,
                                kind: PinFailure::WrongServerKey,
                            })
                            .await;
                        }
                        self.with_link(peer, |l, ctx| l.attempt_failed(conn, ctx))
                            .await;
                    }
                }
            }
            Internal::Conn(conn, ev) => self.on_conn(conn, ev).await,
        }
    }

    async fn on_conn(&mut self, conn: ConnId, ev: ConnEvent) {
        let Some(entry) = self.conns.get_mut(&conn) else {
            return;
        };
        let peer = entry.peer;
        let is_session = self.peers.get(&peer).and_then(|p| p.link.session()) == Some(conn);
        match ev {
            ConnEvent::HelloReceived(info) => {
                entry.info = Some(info);
                self.with_link(peer, |l, c| l.hello_received(conn, c)).await;
            }
            ConnEvent::Message { msg_id, body } => {
                if is_session {
                    self.emit(TransportEvent::Message { peer, msg_id, body })
                        .await;
                }
            }
            ConnEvent::CapsChanged {
                caps,
                peer_caps,
                local_caps,
            } => {
                if let Some(info) = entry.info.as_mut() {
                    info.caps = caps.clone();
                    info.local_caps = local_caps.clone();
                    info.hello.caps = peer_caps.clone();
                }
                if is_session {
                    self.emit(TransportEvent::CapsChanged {
                        peer,
                        caps,
                        peer_caps,
                        local_caps,
                    })
                    .await;
                }
            }
            ConnEvent::FsRequest { request, call } => {
                if is_session {
                    self.emit(TransportEvent::FsRequest {
                        peer,
                        request,
                        call,
                    })
                    .await;
                }
            }
            ConnEvent::PullFinished {
                transfer_id,
                result,
            } => {
                self.emit(TransportEvent::PullFinished {
                    peer,
                    transfer_id,
                    result,
                })
                .await;
            }
            ConnEvent::ProbeFailed => {
                if let Some(p) = self.peers.get_mut(&peer) {
                    p.link.probe_failed(conn);
                }
            }
            ConnEvent::Closed(end) => {
                entry.end = Some(end);
                entry.tx = None;
                let remote = entry.remote;
                let _ = entry;
                if end == SessionEnd::PinRejected
                    && let Some(remote) = remote
                {
                    tracing::info!(%peer, %remote, "peer rejected our key");
                    self.emit(TransportEvent::PinFailure {
                        peer: Some(peer),
                        remote,
                        kind: PinFailure::RejectedByPeer,
                    })
                    .await;
                }
                let dial_end = match end {
                    SessionEnd::PeerClosed(CloseCode::DuplicateConnection) => ConnEnd::Duplicate,
                    SessionEnd::PeerClosed(CloseCode::Unpaired)
                    | SessionEnd::LocalClosed(CloseCode::Unpaired) => ConnEnd::Unpaired,
                    _ => ConnEnd::Other,
                };
                self.with_link(peer, |l, c| l.closed(conn, dial_end, c))
                    .await;
                // SessionDown (if any) has been emitted and removed the entry.
                self.conns.remove(&conn);
            }
        }
    }
}

/// Answer a command for a session that does not exist.
fn no_session(cmd: ConnCmd) {
    match cmd {
        ConnCmd::Send { reply, .. } => {
            let _ = reply.send(Err(SendError::NoSession));
        }
        ConnCmd::Pull { reply, .. } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::PullFile { reply, .. } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::Shared { reply } => {
            let _ = reply.send(Err(PullError::NoSession));
        }
        ConnCmd::Serve { reply, .. } | ConnCmd::ServeFile { reply, .. } => {
            let _ = reply.send(Err(ServeError::NoSession));
        }
        ConnCmd::Ping { reply } => {
            let _ = reply.send(Err(PingError::NoSession));
        }
        ConnCmd::Unpair { done } => {
            let _ = done.send(());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use nibble_proto::ControlReader;
    use nibble_proto::message::WireMessage;
    use nibble_proto::v1::Envelope;
    use tokio::sync::Semaphore;

    use crate::config::{BindAddr, BindConfig};
    use crate::default_caps;

    /// Pauses authorized inbound sessions before the handoff (SR2-03 test hook).
    #[derive(Clone)]
    pub(super) struct HandoffGate {
        reached: mpsc::UnboundedSender<()>,
        release: Arc<Semaphore>,
    }

    impl HandoffGate {
        pub(super) async fn pass(shared: &Shared) {
            let gate = shared
                .handoff_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if let Some(g) = gate {
                let _ = g.reached.send(());
                if let Ok(p) = g.release.acquire().await {
                    p.forget();
                }
            }
        }
    }

    impl Transport {
        async fn has_peer(&self, peer: DeviceId) -> bool {
            let (reply, rx) = oneshot::channel();
            self.send_cmd(Command::HasPeer { peer, reply });
            rx.await.unwrap_or(false)
        }
    }

    fn config() -> TransportConfig {
        TransportConfig {
            bind: BindConfig {
                addr: BindAddr::Specific("127.0.0.1".parse().unwrap()),
                port: 0,
            },
            ..TransportConfig::default()
        }
    }

    /// SR2-03: a peer removed while its inbound handshake is between authorization and the
    /// manager's handoff gets no `Hello`, and the manager keeps no state for it.
    #[tokio::test]
    async fn peer_removed_before_handoff_gets_no_session() {
        let id = Arc::new(Identity::generate());
        let pins = SharedPins::new([]);
        let (t, mut ev) = Transport::start(config(), id.clone(), pins.clone())
            .await
            .unwrap();
        let (reached_tx, mut reached) = mpsc::unbounded_channel();
        let release = Arc::new(Semaphore::new(0));
        *t.shared.handoff_gate.lock().unwrap() = Some(HandoffGate {
            reached: reached_tx,
            release: release.clone(),
        });

        let client_id = Identity::generate();
        let client_pk = client_id.public_key();
        pins.insert(client_pk);
        t.set_peer(client_pk, None);

        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let tls = session_client_config(&client_id, &id.public_key()).unwrap();
        let cc = quic_client(tls, &t.shared.cfg).unwrap().udp;
        let conn = client
            .connect_with(cc, t.local_addr(), SERVER_NAME)
            .unwrap()
            .await
            .expect("handshake");
        // The dialer sends Hello first (03 §3.5).
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let hello = Envelope {
            msg_id: 1,
            body: Some(envelope::Body::Hello(Hello {
                display_name: "client".into(),
                caps: default_caps(),
                ..Default::default()
            })),
        };
        let mut buf = BytesMut::new();
        hello.encode_frame(&mut buf).unwrap();
        send.write_all(&buf).await.unwrap();

        // Paused after authorization: unpair now.
        timeout(Duration::from_secs(5), reached.recv())
            .await
            .expect("handoff reached")
            .unwrap();
        pins.remove(&client_pk);
        t.remove_peer(client_pk.device_id(), CloseCode::Unpaired);
        assert!(!t.has_peer(client_pk.device_id()).await, "removed");
        release.add_permits(1);

        // Closed with NO_ERROR, without our Hello.
        let mut rd = ControlReader::new();
        let mut pending = BytesMut::new();
        let mut got_envelope = false;
        let read = timeout(Duration::from_secs(5), async {
            let mut b = [0u8; 4096];
            loop {
                match recv.read(&mut b).await {
                    Ok(Some(n)) => {
                        pending.extend_from_slice(&b[..n]);
                        if let Ok(Some(_)) = rd.read_buf(&mut pending) {
                            got_envelope = true;
                        }
                    }
                    _ => return,
                }
            }
        })
        .await;
        assert!(read.is_ok(), "the connection ends");
        assert!(!got_envelope, "no Hello sent to a removed peer");
        match conn.close_reason() {
            Some(ConnectionError::ApplicationClosed(c)) => {
                assert_eq!(c.error_code, CloseCode::NoError.varint());
            }
            other => panic!("unexpected end {other:?}"),
        }
        assert!(!t.has_peer(client_pk.device_id()).await, "no PeerState");
        assert!(t.sessions().await.is_empty());
        assert_eq!(t.stats().unauthorized, 1);
        while let Ok(e) = ev.try_recv() {
            assert!(
                !matches!(e, TransportEvent::SessionUp(_)),
                "no session for a removed peer"
            );
        }
        t.shutdown().await;
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers for the loopback integration tests: transport nodes with short timeouts, a raw
//! quinn client for protocol-level probes, and event waiting.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use nibble_crypto::{
    DeviceId, Identity, PublicKey, SharedPins, pairing_client_config, session_client_config,
};
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{Envelope, Hello, envelope};
use nibble_proto::{ControlReader, PairReader};
use nibble_transport::config::{handshake_transport_config, tcp_transport_config};
use nibble_transport::dial::DialTiming;
use nibble_transport::socket::FilteredSocket;
use nibble_transport::tcp::{Carrier, Link, TcpMux};
use nibble_transport::{
    BindAddr, BindConfig, Timeouts, Transport, TransportConfig, TransportEvent, Via, default_caps,
};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{Connection, ConnectionError, Endpoint, EndpointConfig, RecvStream, SendStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::timeout;

pub const LOOPBACK4: &str = "127.0.0.1";

/// Timeouts and dial timing short enough for tests.
pub fn test_config(ip: &str) -> TransportConfig {
    TransportConfig {
        bind: BindConfig {
            addr: BindAddr::Specific(ip.parse().unwrap()),
            port: 0,
        },
        timeouts: Timeouts {
            handshake: Duration::from_secs(3),
            hello: Duration::from_secs(2),
            stream_header: Duration::from_secs(1),
            payload_stall: Duration::from_secs(2),
            ..Timeouts::default()
        },
        dial: DialTiming {
            hi_grace_ms: 300,
            hi_jitter_ms: 100,
            stagger_ms: 50,
            tcp_delay_ms: 300,
            tcp_delay_again_ms: 100,
            backoff_initial_ms: 100,
            backoff_max_ms: 1_000,
            ..DialTiming::default()
        },
        ..TransportConfig::default()
    }
}

pub struct Node {
    pub t: Transport,
    pub ev: mpsc::Receiver<TransportEvent>,
    pub id: Arc<Identity>,
    pub pins: Arc<SharedPins>,
}

impl Node {
    pub async fn start(cfg: TransportConfig) -> Self {
        Self::with_identity(cfg, Identity::generate()).await
    }

    pub async fn with_identity(cfg: TransportConfig, identity: Identity) -> Self {
        let id = Arc::new(identity);
        let pins = SharedPins::new([]);
        let (t, ev) = Transport::start(cfg, id.clone(), pins.clone())
            .await
            .expect("start");
        Self { t, ev, id, pins }
    }

    pub fn pk(&self) -> PublicKey {
        self.id.public_key()
    }

    pub fn device(&self) -> DeviceId {
        self.id.device_id()
    }

    pub fn addr(&self) -> SocketAddr {
        self.t.local_addr()
    }

    /// Pin and add `other`, without addresses.
    pub fn trust(&self, other: &Node) {
        self.pins.insert(other.pk());
        self.t.set_peer(other.pk(), None);
    }

    /// Wait for an event matching `f`; panics after `wait`.
    pub async fn expect<T>(
        &mut self,
        wait: Duration,
        mut f: impl FnMut(&TransportEvent) -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match timeout(left, self.ev.recv()).await {
                Ok(Some(e)) => {
                    if let Some(t) = f(&e) {
                        return t;
                    }
                }
                Ok(None) => panic!("event channel closed"),
                Err(_) => panic!("no matching event within {wait:?}"),
            }
        }
    }

    /// Assert that no event matching `f` arrives within `wait`.
    pub async fn quiet(&mut self, wait: Duration, mut f: impl FnMut(&TransportEvent) -> bool) {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match timeout(left, self.ev.recv()).await {
                Ok(Some(e)) => assert!(!f(&e), "unexpected event {e:?}"),
                Ok(None) | Err(_) => return,
            }
        }
    }

    pub async fn session_up(&mut self, wait: Duration) -> nibble_transport::SessionInfo {
        self.expect(wait, |e| match e {
            TransportEvent::SessionUp(i) => Some((**i).clone()),
            _ => None,
        })
        .await
    }
}

/// A network that lets no UDP in.
pub fn without_udp(mut cfg: TransportConfig) -> TransportConfig {
    cfg.datagram_filter = Some(Arc::new(|_| false));
    cfg
}

/// Pair `a` and `b` and give each the other's address.
pub fn link(a: &Node, b: &Node) {
    a.trust(b);
    b.trust(a);
    a.t.set_addresses(b.device(), vec![b.addr()], false);
    b.t.set_addresses(a.device(), vec![a.addr()], false);
}

/// Two nodes with a session between them.
pub async fn session_pair() -> (Node, Node) {
    session_pair_over(Via::Udp).await
}

/// The same over UDP, or over TCP because UDP is blocked.
pub async fn session_pair_over(via: Via) -> (Node, Node) {
    let cfg = || match via {
        Via::Udp => test_config(LOOPBACK4),
        Via::Tcp => without_udp(test_config(LOOPBACK4)),
    };
    let mut a = Node::start(cfg()).await;
    let mut b = Node::start(cfg()).await;
    link(&a, &b);
    assert_eq!(a.session_up(Duration::from_secs(5)).await.via, via);
    b.session_up(Duration::from_secs(5)).await;
    (a, b)
}

/// Forwards TCP connections to a node, slowly or, while `rate` is 0, not at all.
pub struct Relay {
    pub addr: SocketAddr,
    /// Bytes per second.
    pub rate: Arc<AtomicU64>,
}

impl Relay {
    pub async fn start(target: SocketAddr, rate: u64) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rate = Arc::new(AtomicU64::new(rate));
        let r = rate.clone();
        tokio::spawn(async move {
            while let Ok((a, _)) = listener.accept().await {
                // Small buffers, so that what waits, waits at the sender.
                let out = tokio::net::TcpSocket::new_v4().unwrap();
                let _ = out.set_recv_buffer_size(16 << 10);
                let Ok(b) = out.connect(target).await else {
                    continue;
                };
                let (ar, aw) = a.into_split();
                let (br, bw) = b.into_split();
                tokio::spawn(forward(ar, bw, r.clone()));
                tokio::spawn(forward(br, aw, r.clone()));
            }
        });
        Self { addr, rate }
    }
}

async fn forward(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    rate: Arc<AtomicU64>,
) {
    let mut buf = vec![0; 8 << 10];
    loop {
        let rate = rate.load(std::sync::atomic::Ordering::Relaxed);
        if rate == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        let n = match from.read(&mut buf).await {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_secs_f64(n as f64 / rate as f64)).await;
    }
}

/// A raw quinn client endpoint for protocol probes, over UDP or TCP.
pub struct Raw {
    pub ep: Endpoint,
    pub id: Arc<Identity>,
    /// Set for TCP; the TCP connections last as long as the client.
    tcp: Option<(Arc<TcpMux>, Mutex<Vec<Carrier>>)>,
}

impl Raw {
    pub fn new(id: Identity) -> Self {
        Self::with_filter(id, Arc::new(|_, _| true))
    }

    pub fn tcp(id: Identity) -> Self {
        let mux = TcpMux::new();
        Self {
            ep: mux.endpoint(None).unwrap(),
            id: Arc::new(id),
            tcp: Some((mux, Mutex::default())),
        }
    }

    pub fn over(via: Via, id: Identity) -> Self {
        match via {
            Via::Udp => Self::new(id),
            Via::Tcp => Self::tcp(id),
        }
    }

    async fn connect(
        &self,
        tls: rustls::ClientConfig,
        addr: SocketAddr,
    ) -> Result<Connection, ConnectionError> {
        let mut cfg = Self::client(tls);
        let Some((mux, carriers)) = &self.tcp else {
            return self
                .ep
                .connect_with(cfg, addr, "nibble.invalid")
                .unwrap()
                .await;
        };
        cfg.transport_config(Arc::new(tcp_transport_config(&Timeouts::default())));
        let guard = mux.connect(addr, None, None).await.unwrap();
        let conn = self.on_link(cfg, guard.link()).await?;
        let carrier = Carrier::new(guard, &conn);
        carriers.lock().unwrap().push(carrier);
        Ok(conn)
    }

    async fn on_link(
        &self,
        cfg: quinn::ClientConfig,
        link: &Link,
    ) -> Result<Connection, ConnectionError> {
        let connecting = self
            .ep
            .connect_with(cfg, link.key(), "nibble.invalid")
            .unwrap();
        tokio::select! {
            r = connecting => r,
            () = link.broken() => Err(ConnectionError::Reset),
        }
    }

    /// Start a `nibble/1` handshake on an existing TCP connection.
    pub async fn again_on(
        &self,
        link: &Link,
        server: &PublicKey,
    ) -> Result<Connection, ConnectionError> {
        let mut cfg = Self::client(session_client_config(&self.id, server).unwrap());
        cfg.transport_config(Arc::new(tcp_transport_config(&Timeouts::default())));
        self.on_link(cfg, link).await
    }

    /// [`Raw::session`] over TCP; the caller owns the TCP connection.
    pub async fn connect_owned(
        &self,
        server: &PublicKey,
        addr: SocketAddr,
    ) -> (Connection, Carrier, Arc<Link>) {
        let (mux, _) = self.tcp.as_ref().unwrap();
        let guard = mux.connect(addr, None, None).await.unwrap();
        let link = guard.link().clone();
        let conn = self.again_on(&link, server).await.expect("connect");
        let carrier = Carrier::new(guard, &conn);
        (conn, carrier, link)
    }

    /// Take over a TCP connection that somebody dialed to us.
    pub fn adopt(&self, stream: tokio::net::TcpStream, remote: SocketAddr) -> Arc<Link> {
        let (mux, _) = self.tcp.as_ref().unwrap();
        let (link, run) = mux.attach(stream, remote, true).unwrap();
        tokio::spawn(run);
        link
    }

    /// End all TCP connections as if the process had been killed.
    pub fn kill(&self) {
        self.tcp.as_ref().unwrap().0.close_all();
    }

    /// A client whose socket drops everything it receives (its handshakes stall).
    pub fn stalled(id: Identity) -> Self {
        Self::with_filter(id, Arc::new(|_, _| false))
    }

    pub fn with_filter(id: Identity, filter: nibble_transport::socket::RecvFilter) -> Self {
        Self::bound_at("127.0.0.1", id, filter)
    }

    /// A client bound to `ip` port 0 (another loopback address is another pre-auth source).
    pub fn bound_at(ip: &str, id: Identity, filter: nibble_transport::socket::RecvFilter) -> Self {
        let sock = std::net::UdpSocket::bind((ip.parse::<std::net::IpAddr>().unwrap(), 0)).unwrap();
        sock.set_nonblocking(true).unwrap();
        let socket = FilteredSocket::new(sock, filter, Arc::new(AtomicU64::new(0))).unwrap();
        let ep = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap();
        Self {
            ep,
            id: Arc::new(id),
            tcp: None,
        }
    }

    fn client(tls: rustls::ClientConfig) -> quinn::ClientConfig {
        let quic = QuicClientConfig::try_from(Arc::new(tls)).unwrap();
        let mut c = quinn::ClientConfig::new(Arc::new(quic));
        c.transport_config(Arc::new(handshake_transport_config(&Timeouts::default())));
        c
    }

    /// Connect on `nibble/1` expecting `server`.
    pub async fn session(
        &self,
        server: &PublicKey,
        addr: SocketAddr,
    ) -> Result<Connection, ConnectionError> {
        self.connect(session_client_config(&self.id, server).unwrap(), addr)
            .await
    }

    /// Connect on `nibble-pair/1` expecting `server`.
    pub async fn pairing(
        &self,
        server: &PublicKey,
        addr: SocketAddr,
    ) -> Result<Connection, ConnectionError> {
        self.connect(pairing_client_config(&self.id, server).unwrap(), addr)
            .await
    }
}

pub fn hello(minor: u32) -> Envelope {
    Envelope {
        msg_id: 1,
        body: Some(envelope::Body::Hello(Hello {
            proto_minor: minor,
            display_name: "raw".into(),
            caps: default_caps(),
            ..Default::default()
        })),
    }
}

pub async fn write_env(send: &mut SendStream, env: &Envelope) {
    let mut buf = BytesMut::new();
    env.encode_frame(&mut buf).unwrap();
    send.write_all(&buf).await.unwrap();
}

/// Read the next envelope (None: stream ended or failed).
pub async fn read_env(
    recv: &mut RecvStream,
    rd: &mut ControlReader,
    pending: &mut BytesMut,
) -> Option<Envelope> {
    loop {
        if let Ok(Some(e)) = rd.read_buf(pending) {
            return Some(e);
        }
        let mut buf = [0u8; 4096];
        match recv.read(&mut buf).await {
            Ok(Some(n)) => pending.extend_from_slice(&buf[..n]),
            _ => return None,
        }
    }
}

/// A raw client that completed the `Hello` exchange as dialer.
pub struct RawSession {
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    pub rd: ControlReader,
    pub pending: BytesMut,
    pub next_id: u64,
}

impl RawSession {
    pub async fn open(raw: &Raw, server: &PublicKey, addr: SocketAddr) -> Self {
        let conn = raw.session(server, addr).await.expect("connect");
        let (mut send, recv) = conn.open_bi().await.unwrap();
        write_env(&mut send, &hello(0)).await;
        let mut s = Self {
            conn,
            send,
            recv,
            rd: ControlReader::new(),
            pending: BytesMut::new(),
            next_id: 2,
        };
        let first = s.read().await.expect("server hello");
        assert!(matches!(first.body, Some(envelope::Body::Hello(_))));
        // Both Hellos exchanged: raise our limits like a real peer (03 §3.2).
        s.conn.set_max_concurrent_uni_streams(16u32.into());
        s.conn.set_max_concurrent_bi_streams(4u32.into());
        s.conn.set_receive_window((8u32 << 20).into());
        s
    }

    pub async fn send_body(&mut self, body: envelope::Body) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        write_env(
            &mut self.send,
            &Envelope {
                msg_id: id,
                body: Some(body),
            },
        )
        .await;
        id
    }

    pub async fn read(&mut self) -> Option<Envelope> {
        read_env(&mut self.recv, &mut self.rd, &mut self.pending).await
    }

    /// Read until an envelope matches `f` (skipping Pings etc.), within `wait`.
    pub async fn read_until<T>(
        &mut self,
        wait: Duration,
        mut f: impl FnMut(&Envelope) -> Option<T>,
    ) -> Option<T> {
        timeout(wait, async {
            loop {
                let e = self.read().await?;
                if let Some(t) = f(&e) {
                    return Some(t);
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

/// The application close code of a closed connection.
pub async fn close_code(conn: &Connection) -> Option<u64> {
    match timeout(Duration::from_secs(5), conn.closed()).await {
        Ok(ConnectionError::ApplicationClosed(c)) => Some(c.error_code.into_inner()),
        Ok(ConnectionError::ConnectionClosed(c)) => Some(u64::from(c.error_code)),
        _ => None,
    }
}

pub fn pair_reader() -> PairReader {
    PairReader::new()
}

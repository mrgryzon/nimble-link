// SPDX-License-Identifier: GPL-3.0-or-later
//! QUIC inside TCP for networks that block UDP (docs/protocol/03 §3.9). [`TcpMux`] looks like a UDP
//! socket to a second quinn endpoint: a datagram for a peer goes into that peer's TCP connection
//! (a *link*), and packets from all links come out as received datagrams. TLS, keys, streams and
//! limits are quinn's and unchanged.
//!
//! - **Addresses.** quinn tells links apart by the remote address, so each link gets its own: the
//!   real one as IPv6, with a serial number in the flow label. No packet of one link can reach a
//!   connection on another. [`real_addr`] gives the address to show.
//! - **Full queue: drop.** quinn asks a socket whether it is writable without saying for which peer,
//!   so "not writable" for one stalled peer would hold up the others. Dropped packets are what a
//!   full UDP path does too, and QUIC's congestion control slows down because of them.
//! - **Memory** per link: at most [`QUEUE_BYTES`] queued and as much again being written, plus the
//!   read buffer (one incomplete packet and [`READ_CHUNK`]). All links share a receive queue of
//!   [`RECV_QUEUE`] packets.
//! - **Tasks:** one per link, at most [`MAX_LINKS`].

pub mod frame;

use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Connection, Endpoint, EndpointConfig, UdpPoller};
use socket2::{Domain, Protocol, SockRef, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::codes::CloseCode;
use crate::config::BindHook;
use frame::{FrameReader, MAX_PACKET, put_packet};

/// The size of the QUIC packets we send on a TCP connection (measured, ADR 0014). Two must fit into
/// the 12 000 bytes that quinn sends before the first acknowledgement: with one, that is delayed, and
/// a packet that does not fit at all is never sent.
pub const SEND_PACKET: u16 = 4_096;
/// Queued bytes per link, not counting those being written.
pub const QUEUE_BYTES: usize = 256 << 10;
/// The kernel's send buffer per connection. Left alone it grows to megabytes, and everything sent
/// later (text during an image) waits behind it.
const KERNEL_SEND_BUFFER: usize = 128 << 10;
/// Received packets waiting for quinn, all links together.
const RECV_QUEUE: usize = 64;
/// Room for each read.
const READ_CHUNK: usize = 64 << 10;
/// Most links at once: 8 sessions, 8 dials, 2 pairings, 2 not authenticated, and those closing.
pub const MAX_LINKS: usize = 32;
/// How long a link stays open for quinn's last packets (`CONNECTION_CLOSE`, TLS alerts).
const LINGER: Duration = Duration::from_millis(250);
/// After a link broke: time for quinn to process a close code that came just before.
const BROKEN_GRACE: Duration = Duration::from_millis(500);
/// Connections the kernel completes before we accept them.
const BACKLOG: i32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Keep going.
    No,
    /// Close after [`LINGER`].
    Soon,
    /// Close.
    Now,
}

/// One TCP connection and its queue.
pub struct Link {
    key: SocketAddr,
    inbound: bool,
    out: Mutex<BytesMut>,
    out_ready: Notify,
    /// It carries a QUIC connection already (there is never a second one).
    claimed: AtomicBool,
    authenticated: watch::Sender<bool>,
    stop: watch::Sender<Stop>,
    broken: watch::Sender<bool>,
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("key", &self.key)
            .field("inbound", &self.inbound)
            .finish_non_exhaustive()
    }
}

async fn becomes<T>(tx: &watch::Sender<T>, f: impl FnMut(&T) -> bool) {
    // It cannot fail: we hold the sender.
    let _ = tx.subscribe().wait_for(f).await;
}

impl Link {
    /// The address quinn knows this link by.
    pub fn key(&self) -> SocketAddr {
        self.key
    }

    /// The QUIC handshake is done: the time limit for it no longer applies.
    pub(crate) fn set_authenticated(&self) {
        self.authenticated.send_replace(true);
    }

    pub(crate) async fn authenticated(&self) {
        becomes(&self.authenticated, |a| *a).await;
    }

    /// Returns once the TCP connection has ended.
    pub async fn broken(&self) {
        becomes(&self.broken, |b| *b).await;
    }

    /// Close without waiting for anything.
    pub(crate) fn close_now(&self) {
        self.stop.send_replace(Stop::Now);
    }

    fn close_soon(&self) {
        self.stop.send_if_modified(|s| {
            let go = *s == Stop::No;
            if go {
                *s = Stop::Soon;
            }
            go
        });
    }

    fn queue(&self, packet: &[u8]) -> bool {
        let ok = put_packet(&mut lock(&self.out), packet, QUEUE_BYTES);
        if ok {
            self.out_ready.notify_one();
        }
        ok
    }

    async fn stopped(&self) {
        becomes(&self.stop, |s| *s != Stop::No).await;
        let _ = timeout(LINGER, becomes(&self.stop, |s| *s == Stop::Now)).await;
    }
}

/// Closes a link once nothing uses it any more.
#[derive(Debug)]
pub struct LinkGuard(Arc<Link>);

impl LinkGuard {
    /// The link.
    pub fn link(&self) -> &Arc<Link> {
        &self.0
    }
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.0.close_soon();
    }
}

/// Belongs to the owner of a QUIC connection on a link and ties the two together: when the link
/// breaks, the QUIC connection is closed (it would only notice at the idle timeout), and when the
/// owner drops this, the link closes.
#[derive(Debug)]
pub struct Carrier {
    _guard: LinkGuard,
    watch: AbortHandle,
}

impl Carrier {
    /// Tie `conn` to the link of `guard`.
    pub fn new(guard: LinkGuard, conn: &Connection) -> Self {
        let (link, conn) = (guard.0.clone(), conn.clone());
        let watch = tokio::spawn(async move {
            link.broken().await;
            if timeout(BROKEN_GRACE, conn.closed()).await.is_err() {
                conn.close(CloseCode::NoError.varint(), b"tcp connection ended");
            }
        })
        .abort_handle();
        Self {
            _guard: guard,
            watch,
        }
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        // It holds a handle of the connection, which would keep it open.
        self.watch.abort();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The peer's real address, from the address quinn has for a link.
pub fn real_addr(key: SocketAddr) -> SocketAddr {
    match (key.ip().to_canonical(), key) {
        (IpAddr::V6(ip), SocketAddr::V6(k)) => {
            SocketAddrV6::new(ip, k.port(), 0, k.scope_id()).into()
        }
        (ip, _) => SocketAddr::new(ip, key.port()),
    }
}

/// The links of one endpoint, as a socket for quinn.
pub struct TcpMux {
    links: Mutex<HashMap<SocketAddr, Arc<Link>>>,
    serial: AtomicU32,
    tx: mpsc::Sender<(SocketAddr, Bytes)>,
    rx: Mutex<mpsc::Receiver<(SocketAddr, Bytes)>>,
    dropped: AtomicU64,
}

impl fmt::Debug for TcpMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpMux")
            .field("links", &self.links())
            .finish_non_exhaustive()
    }
}

/// Removes a link when its task ends or is dropped.
struct Detach {
    mux: Arc<TcpMux>,
    link: Arc<Link>,
}

impl Drop for Detach {
    fn drop(&mut self) {
        lock(&self.mux.links).remove(&self.link.key);
        self.link.broken.send_replace(true);
    }
}

impl TcpMux {
    /// No links yet.
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::channel(RECV_QUEUE);
        Arc::new(Self {
            links: Mutex::default(),
            serial: AtomicU32::new(0),
            tx,
            rx: Mutex::new(rx),
            dropped: AtomicU64::new(0),
        })
    }

    /// A quinn endpoint on these links.
    pub fn endpoint(self: &Arc<Self>, server: Option<quinn::ServerConfig>) -> io::Result<Endpoint> {
        let mut cfg = EndpointConfig::default();
        cfg.max_udp_payload_size(MAX_PACKET as u16)
            .map_err(io::Error::other)?;
        Endpoint::new_with_abstract_socket(cfg, server, self.clone(), Arc::new(quinn::TokioRuntime))
    }

    /// Links open now.
    pub fn links(&self) -> usize {
        lock(&self.links).len()
    }

    /// Packets dropped because the queue of their link was full.
    pub fn dropped_packets(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Close every link (the socket's network went away).
    pub fn close_all(&self) {
        for l in lock(&self.links).values() {
            l.close_now();
        }
    }

    fn key(&self, remote: SocketAddr) -> SocketAddr {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let (ip, scope) = match remote {
            SocketAddr::V4(a) => (a.ip().to_ipv6_mapped(), 0),
            SocketAddr::V6(a) => (*a.ip(), a.scope_id()),
        };
        SocketAddrV6::new(ip, remote.port(), serial, scope).into()
    }

    /// Make a connected stream a link. The future runs it: it ends when the connection does, and
    /// dropping it closes the connection. `None` at [`MAX_LINKS`].
    pub fn attach(
        self: &Arc<Self>,
        stream: TcpStream,
        remote: SocketAddr,
        inbound: bool,
    ) -> Option<(Arc<Link>, impl Future<Output = ()> + Send + 'static)> {
        // Neither is needed for correct work.
        let _ = stream.set_nodelay(true);
        let _ = SockRef::from(&stream).set_send_buffer_size(KERNEL_SEND_BUFFER);
        let link = Arc::new(Link {
            key: self.key(remote),
            inbound,
            out: Mutex::default(),
            out_ready: Notify::new(),
            claimed: AtomicBool::new(!inbound),
            authenticated: watch::Sender::new(false),
            stop: watch::Sender::new(Stop::No),
            broken: watch::Sender::new(false),
        });
        {
            let mut links = lock(&self.links);
            if links.len() >= MAX_LINKS {
                return None;
            }
            links.insert(link.key, link.clone());
        }
        let detach = Detach {
            mux: self.clone(),
            link: link.clone(),
        };
        Some((link, run(stream, self.tx.clone(), detach)))
    }

    /// Connect to `remote` from `local` (`None`: the system chooses), after `hook` accepted the
    /// socket. Dial the QUIC connection to the link's [`Link::key`].
    pub async fn connect(
        self: &Arc<Self>,
        remote: SocketAddr,
        local: Option<IpAddr>,
        hook: Option<&BindHook>,
    ) -> io::Result<LinkGuard> {
        let socket = Socket::new(
            Domain::for_address(remote),
            Type::STREAM,
            Some(Protocol::TCP),
        )?;
        if let Some(hook) = hook {
            hook(&socket)?;
        }
        if let Some(ip) = local {
            socket.bind(&SocketAddr::new(ip, 0).into())?;
        }
        socket.set_nonblocking(true)?;
        let stream = TcpSocket::from_std_stream(socket.into())
            .connect(remote)
            .await?;
        let (link, run) = self
            .attach(stream, remote, false)
            .ok_or_else(|| io::Error::other("too many TCP connections"))?;
        tokio::spawn(run);
        Ok(LinkGuard(link))
    }

    /// The link of a new inbound QUIC connection. `None`, and the link is closed, if it carries one
    /// already or if we dialed it: only the dialer may start one, and only one.
    pub(crate) fn claim(&self, key: SocketAddr) -> Option<LinkGuard> {
        let link = lock(&self.links).get(&key).cloned()?;
        if link.claimed.swap(true, Ordering::AcqRel) {
            link.close_now();
            return None;
        }
        Some(LinkGuard(link))
    }
}

async fn run(stream: TcpStream, tx: mpsc::Sender<(SocketAddr, Bytes)>, detach: Detach) {
    let link = &detach.link;
    let (mut rd, mut wr) = stream.into_split();
    let read = async {
        let mut frames = FrameReader::default();
        while let Ok(n) = rd.read_buf(frames.buffer(READ_CHUNK)).await
            && n > 0
        {
            loop {
                match frames.next_packet() {
                    Ok(Some(p)) => {
                        if tx.send((link.key, p)).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!(remote = %real_addr(link.key), error = %e, "closing TCP connection");
                        return;
                    }
                }
            }
        }
    };
    let write = async {
        let mut buf = BytesMut::new();
        loop {
            buf.clear();
            std::mem::swap(&mut *lock(&link.out), &mut buf);
            if buf.is_empty() {
                link.out_ready.notified().await;
            } else if wr.write_all(&buf).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = read => {}
        () = write => {}
        () = link.stopped() => {}
    }
}

/// Listen for TCP on `addr`, the address and port of the UDP socket, after `hook` accepted the socket.
pub fn listen(addr: SocketAddr, hook: Option<&BindHook>) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        // As for UDP: some platforms refuse it.
        let _ = socket.set_only_v6(!addr.ip().is_unspecified());
    }
    // Otherwise connections of the last run would hold the port for a minute. Not on Windows, where
    // it would let others share the port.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if let Some(hook) = hook {
        hook(&socket)?;
    }
    socket.bind(&addr.into())?;
    socket.listen(BACKLOG)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

/// Always writable: a full queue drops (see the module docs).
#[derive(Debug)]
struct Writable;

impl UdpPoller for Writable {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for TcpMux {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable)
    }

    fn try_send(&self, t: &Transmit<'_>) -> io::Result<()> {
        // No link: dropped, like a UDP packet to a host that is gone.
        let Some(link) = lock(&self.links).get(&t.destination).cloned() else {
            return Ok(());
        };
        let size = t.segment_size.unwrap_or(t.contents.len()).max(1);
        for packet in t.contents.chunks(size) {
            if !link.queue(packet) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = lock(&self.rx);
        let mut n = 0;
        for (buf, meta) in bufs.iter_mut().zip(meta) {
            match rx.poll_recv(cx) {
                Poll::Ready(Some((key, packet))) => {
                    let len = packet.len().min(buf.len());
                    buf[..len].copy_from_slice(&packet[..len]);
                    *meta = RecvMeta::default();
                    meta.addr = key;
                    meta.len = len;
                    meta.stride = len;
                    n += 1;
                }
                // The channel never closes: `self` holds a sender.
                _ => break,
            }
        }
        if n == 0 {
            Poll::Pending
        } else {
            Poll::Ready(Ok(n))
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        // Only its family matters to quinn, and every key is IPv6.
        Ok((Ipv6Addr::UNSPECIFIED, 0).into())
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::sleep;

    #[tokio::test]
    async fn keys_are_unique_and_give_back_the_address() {
        let mux = TcpMux::new();
        for a in ["192.0.2.1:5000", "[2001:db8::1]:5000", "[fe80::1%3]:5000"] {
            let a: SocketAddr = a.parse().unwrap();
            let (k1, k2) = (mux.key(a), mux.key(a));
            assert_ne!(k1, k2);
            assert_eq!(real_addr(k1), a);
            assert_eq!(real_addr(k2), a);
        }
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:7".parse().unwrap();
        assert_eq!(real_addr(mapped), "192.0.2.1:7".parse().unwrap());
    }

    /// A peer that does not read costs its queue and nothing more, and packets for an unknown
    /// address go nowhere.
    #[tokio::test]
    async fn a_stalled_link_drops_and_stays_bounded() {
        let listener = listen("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let mux = TcpMux::new();
        let guard = mux
            .connect(listener.local_addr().unwrap(), None, None)
            .await
            .unwrap();
        let _silent = listener.accept().await.unwrap();
        let packet = vec![1u8; usize::from(SEND_PACKET)];
        let send = |to: SocketAddr| {
            let t = Transmit {
                destination: to,
                ecn: None,
                contents: &packet,
                segment_size: None,
                src_ip: None,
            };
            mux.try_send(&t).unwrap();
        };
        send("[::1]:9".parse().unwrap());
        assert_eq!(mux.dropped_packets(), 0);
        for _ in 0..4_000 {
            send(guard.link().key());
            tokio::task::yield_now().await;
        }
        assert!(mux.dropped_packets() > 0);
        assert!(lock(&guard.link().out).len() <= QUEUE_BYTES);
        // It closes although nothing can be written.
        drop(guard);
        timeout(Duration::from_secs(2), async {
            while mux.links() > 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closed");
    }

    #[tokio::test]
    async fn links_are_limited() {
        let listener = listen("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let addr = listener.local_addr().unwrap();
        let mux = TcpMux::new();
        let mut guards = Vec::new();
        for _ in 0..MAX_LINKS {
            guards.push(mux.connect(addr, None, None).await.unwrap());
        }
        assert!(mux.connect(addr, None, None).await.is_err());
        mux.close_all();
        for g in &guards {
            timeout(Duration::from_secs(2), g.link().broken())
                .await
                .expect("closed");
        }
        assert_eq!(mux.links(), 0);
    }

    #[tokio::test]
    async fn a_refusing_hook_stops_both_directions() {
        let hook: BindHook = Arc::new(|_: &Socket| Err(io::Error::other("no network")));
        assert!(listen("127.0.0.1:0".parse().unwrap(), Some(&hook)).is_err());
        let to = "127.0.0.1:9".parse().unwrap();
        assert!(TcpMux::new().connect(to, None, Some(&hook)).await.is_err());
    }
}

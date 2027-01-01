// SPDX-License-Identifier: GPL-3.0-or-later
//! The endpoint's one UDP socket (docs/protocol/03 §3.1): bind with a hook, per-install port with
//! ephemeral fallback, and a receive filter that drops datagrams from sources that are not local
//! scope before quinn sees them, so such sources get no response at all (no Retry, no Version
//! Negotiation, no stateless reset).

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, Weak};
use std::task::{Context, Poll};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use socket2::{Domain, Protocol, Socket, Type};

use crate::config::{BindAddr, BindConfig, BindHook};

/// The result of a bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    /// The bound local address (with the actual port).
    pub local: SocketAddr,
    /// The requested per-install port was used (false: it was busy, an ephemeral port is used
    /// for this run; advertise that one, 03 §3.1).
    pub preferred_port: bool,
    /// We also listen for TCP on that port (03 §3.9), on at least one address. False if only TCP
    /// could not be bound.
    pub tcp: bool,
}

fn bind_one(addr: SocketAddr, hook: Option<&BindHook>) -> io::Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        let dual = addr.ip().is_unspecified();
        if let Err(e) = socket.set_only_v6(!dual) {
            // Some platforms refuse dual-stack; the socket is then IPv6-only.
            tracing::debug!(error = %e, "could not set IPV6_V6ONLY");
        }
    }
    if let Some(hook) = hook {
        hook(&socket)?;
    }
    socket.bind(&addr.into())?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

fn bind_addr(
    addr: IpAddr,
    port: u16,
    hook: Option<&BindHook>,
) -> io::Result<(std::net::UdpSocket, Bound)> {
    let (socket, preferred_port) = match bind_one(SocketAddr::new(addr, port), hook) {
        Ok(s) => (s, true),
        Err(e) if port != 0 && e.kind() == io::ErrorKind::AddrInUse => {
            tracing::info!(
                port,
                "per-install port is busy; using an ephemeral port for this run"
            );
            (bind_one(SocketAddr::new(addr, 0), hook)?, false)
        }
        Err(e) => return Err(e),
    };
    let local = socket.local_addr()?;
    Ok((
        socket,
        Bound {
            local,
            preferred_port,
            tcp: false,
        },
    ))
}

/// Create, hook and bind the endpoint socket for `cfg`. `Wildcard` binds `[::]` dual-stack,
/// or `0.0.0.0` if IPv6 is unavailable. The per-install port falls back to an ephemeral one
/// when it is busy.
pub fn bind_udp(
    cfg: &BindConfig,
    hook: Option<&BindHook>,
) -> io::Result<(std::net::UdpSocket, Bound)> {
    match cfg.addr {
        BindAddr::Specific(ip) => bind_addr(ip, cfg.port, hook),
        BindAddr::Wildcard => match bind_addr(IpAddr::V6(Ipv6Addr::UNSPECIFIED), cfg.port, hook) {
            Ok(b) => Ok(b),
            // EAFNOSUPPORT (97 on Linux): no IPv6 on this host.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
                ) || e.raw_os_error() == Some(97) =>
            {
                bind_addr(IpAddr::V4(Ipv4Addr::UNSPECIFIED), cfg.port, hook)
            }
            Err(e) => Err(e),
        },
    }
}

/// Decides per received datagram whether quinn may see it (source address, destination IP).
pub type RecvFilter = Arc<dyn Fn(SocketAddr, Option<IpAddr>) -> bool + Send + Sync>;

/// A datagram that closes connections is small; file data is not.
const MAX_GOODBYE: usize = 256;
const MAX_GOODBYES: usize = 32;

/// A small datagram that was sent while closing.
struct Goodbye {
    to: SocketAddr,
    from: Option<IpAddr>,
    data: Vec<u8>,
}

/// A quinn socket that drops received datagrams the filter rejects, and that can let go of the
/// port ([`FilteredSocket::release`]) while quinn still holds it.
pub struct FilteredSocket {
    /// `None`: released.
    inner: RwLock<Option<Arc<dyn AsyncUdpSocket>>>,
    /// They hold the socket too.
    pollers: Mutex<Vec<Weak<PollerSlot>>>,
    local: SocketAddr,
    filter: RecvFilter,
    dropped: Arc<AtomicU64>,
    /// `Some` from [`FilteredSocket::closing`] on: the latest small datagrams.
    goodbyes: Mutex<Option<VecDeque<Goodbye>>>,
}

type PollerSlot = Mutex<Option<Pin<Box<dyn UdpPoller>>>>;

/// `None`: the socket was released, and everything sent goes nowhere.
#[derive(Debug)]
struct Poller(Arc<PollerSlot>);

impl UdpPoller for Poller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match lock(&self.0).as_mut() {
            Some(p) => p.as_mut().poll_writable(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl fmt::Debug for FilteredSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilteredSocket")
            .field("local", &self.local)
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl FilteredSocket {
    /// Wrap `socket` (a tokio-wrapped quinn socket) with `filter`; `dropped` counts dropped
    /// datagram batches.
    pub fn new(
        socket: std::net::UdpSocket,
        filter: RecvFilter,
        dropped: Arc<AtomicU64>,
    ) -> io::Result<Arc<Self>> {
        let local = socket.local_addr()?;
        let inner = quinn::Runtime::wrap_udp_socket(&quinn::TokioRuntime, socket)?;
        Ok(Arc::new(Self {
            inner: RwLock::new(Some(inner)),
            pollers: Mutex::default(),
            local,
            filter,
            dropped,
            goodbyes: Mutex::default(),
        }))
    }

    /// From now on keep the small datagrams that are sent, for [`FilteredSocket::repeat`].
    pub fn closing(&self) {
        lock(&self.goodbyes).get_or_insert_default();
    }

    /// Send what was kept once more, and say whether there was anything. QUIC sends a
    /// `CONNECTION_CLOSE` once; if it gets lost, the peer keeps the connection until the idle
    /// timeout (03 §3.8). A peer that has it ignores the copies.
    pub fn repeat(&self) -> bool {
        let kept = lock(&self.goodbyes);
        let Some(kept) = kept.as_ref().filter(|k| !k.is_empty()) else {
            return false;
        };
        if let Some(s) = self.inner().as_ref() {
            for g in kept {
                let _ = s.try_send(&Transmit {
                    destination: g.to,
                    ecn: None,
                    contents: &g.data,
                    segment_size: None,
                    src_ip: g.from,
                });
            }
        }
        true
    }

    /// Close the socket now. quinn keeps it for a few seconds after a close (longest for a
    /// connection that was still being made), and until then the port would stay open.
    pub fn release(&self) {
        *self.inner.write().unwrap_or_else(|p| p.into_inner()) = None;
        for p in lock(&self.pollers).drain(..).filter_map(|p| p.upgrade()) {
            *lock(&p) = None;
        }
    }

    fn inner(&self) -> RwLockReadGuard<'_, Option<Arc<dyn AsyncUdpSocket>>> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }
}

impl AsyncUdpSocket for FilteredSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        // The lock is held until the poller is listed, so that `release` cannot miss it.
        let inner = self.inner();
        let poller = inner.as_ref().map(|s| s.clone().create_io_poller());
        let slot = Arc::new(Mutex::new(poller));
        let mut all = lock(&self.pollers);
        all.retain(|p| p.strong_count() > 0);
        all.push(Arc::downgrade(&slot));
        Box::pin(Poller(slot))
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        self.inner()
            .as_ref()
            .map_or(Ok(()), |s| s.try_send(transmit))?;
        if let Some(kept) = lock(&self.goodbyes).as_mut()
            && transmit.contents.len() <= MAX_GOODBYE
        {
            if kept.len() == MAX_GOODBYES {
                kept.pop_front();
            }
            kept.push_back(Goodbye {
                to: transmit.destination,
                from: transmit.src_ip,
                data: transmit.contents.to_vec(),
            });
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let inner = self.inner();
        let Some(inner) = inner.as_ref() else {
            return Poll::Pending; // nothing comes any more; quinn is woken by its own events
        };
        loop {
            match inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => {
                    let mut kept = 0;
                    for m in meta.iter_mut().take(n) {
                        if (self.filter)(m.addr, m.dst_ip) {
                            kept += 1;
                        } else {
                            // quinn skips an entry of length 0.
                            m.len = 0;
                            self.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if kept > 0 {
                        return Poll::Ready(Ok(n));
                    }
                    // Everything was dropped: read again (registers the waker when empty).
                }
                other => return other,
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner()
            .as_ref()
            .map_or(1, |s| s.max_transmit_segments())
    }

    fn max_receive_segments(&self) -> usize {
        self.inner()
            .as_ref()
            .map_or(1, |s| s.max_receive_segments())
    }

    fn may_fragment(&self) -> bool {
        self.inner().as_ref().is_none_or(|s| s.may_fragment())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn hook_runs_on_unbound_socket() {
        let seen = Arc::new(Mutex::new(None));
        let s2 = seen.clone();
        let hook: BindHook = Arc::new(move |s: &Socket| {
            let port = s
                .local_addr()
                .ok()
                .and_then(|a| a.as_socket())
                .map_or(0, |a| a.port());
            assert_eq!(port, 0, "hook runs before bind");
            *s2.lock().unwrap() = Some(s.as_raw_fd());
            Ok(())
        });
        let cfg = BindConfig {
            addr: BindAddr::Specific("127.0.0.1".parse().unwrap()),
            port: 0,
        };
        let (sock, bound) = bind_udp(&cfg, Some(&hook)).unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(sock.as_raw_fd()));
        assert_ne!(bound.local.port(), 0);
    }

    #[test]
    fn failing_hook_aborts_bind() {
        let hook: BindHook = Arc::new(|_: &Socket| Err(io::Error::other("no network")));
        assert!(bind_udp(&BindConfig::default(), Some(&hook)).is_err());
    }

    #[test]
    fn busy_port_falls_back_to_ephemeral() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let cfg = BindConfig {
            addr: BindAddr::Specific(ip),
            port: 0,
        };
        let (first, b1) = bind_udp(&cfg, None).unwrap();
        assert!(b1.preferred_port);
        let cfg2 = BindConfig {
            addr: BindAddr::Specific(ip),
            port: b1.local.port(),
        };
        let (_second, b2) = bind_udp(&cfg2, None).unwrap();
        assert!(!b2.preferred_port);
        assert_ne!(b2.local.port(), b1.local.port());
        drop(first);
        // Free again: the persisted port is used.
        let (_third, b3) = bind_udp(&cfg2, None).unwrap();
        assert!(b3.preferred_port);
        assert_eq!(b3.local.port(), b1.local.port());
    }

    #[test]
    fn wildcard_is_dual_stack_or_v4() {
        let (s, b) = bind_udp(&BindConfig::default(), None).unwrap();
        assert!(b.local.ip().is_unspecified());
        drop(s);
    }
}

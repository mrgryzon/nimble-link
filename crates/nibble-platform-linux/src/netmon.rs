// SPDX-License-Identifier: GPL-3.0-or-later
//! Network change monitor: a netlink (`rtnetlink`) subscription to link and IPv4/IPv6 address
//! changes, debounced, reported as [`NetworkEvent::Changed`] (the core then re-reads on-link
//! prefixes, resets reconnect backoff and re-announces).
//!
//! A burst of netlink messages (Wi-Fi roaming, DHCP renewal, `NetworkManager` reconfiguring)
//! becomes one event: it fires [`QUIET`] after the last message, but no later than
//! [`MAX_WAIT`] after the first one, so continuous churn still reports. Both are far below the
//! 5 s reconnect target.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use nibble_core::{IpPrefix, NetworkEvent};
use rtnetlink::constants::{RTMGRP_IPV4_IFADDR, RTMGRP_IPV6_IFADDR, RTMGRP_LINK};
use rtnetlink::sys::{AsyncSocket, SocketAddr};

use crate::iface::{self, IfaceAddr};

/// Quiet time after the last netlink message before an event fires.
pub const QUIET: Duration = Duration::from_millis(400);
/// Longest an event may be postponed by a continuing burst.
pub const MAX_WAIT: Duration = Duration::from_millis(1500);

/// Trailing-edge debounce with a maximum wait, as pure logic over [`Instant`]s.
#[derive(Debug, Clone, Copy)]
pub struct Debouncer {
    quiet: Duration,
    max_wait: Duration,
    first: Option<Instant>,
    last: Instant,
}

impl Debouncer {
    /// A debouncer with these windows.
    pub fn new(quiet: Duration, max_wait: Duration) -> Self {
        Self {
            quiet,
            max_wait,
            first: None,
            last: Instant::now(),
        }
    }

    /// A netlink message arrived at `now`.
    pub fn event(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = now;
    }

    /// When to fire, if an event is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.first
            .map(|f| (self.last + self.quiet).min(f + self.max_wait))
    }

    /// Fire if due at `now` (and clear the pending state).
    pub fn poll(&mut self, now: Instant) -> bool {
        match self.deadline() {
            Some(d) if now >= d => {
                self.first = None;
                true
            }
            _ => false,
        }
    }
}

struct Shared {
    all: RwLock<Vec<IfaceAddr>>,
    extra: RwLock<Vec<IpPrefix>>,
}

/// The running monitor; dropping it stops the thread.
pub struct NetworkMonitor {
    shared: Arc<Shared>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for NetworkMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkMonitor")
    }
}

impl NetworkMonitor {
    /// Subscribe to netlink and start the monitor thread. `on_change` is called on that thread
    /// after every debounced burst (after the interface snapshot was refreshed); keep it short,
    /// `core.on_network(NetworkEvent::Changed)` qualifies. Fails if the netlink socket cannot
    /// be opened (no event is then delivered; the daemon may continue without monitoring).
    pub fn start(on_change: impl Fn(NetworkEvent) + Send + 'static) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            all: RwLock::new(iface::system_interfaces().unwrap_or_default()),
            extra: RwLock::new(Vec::new()),
        });
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("nibble-netmon".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                rt.block_on(run(sh, on_change, stop_rx, ready_tx));
            })?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                stop: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::other("netlink monitor did not start")),
        }
    }

    /// Set the user's `extra_local_prefixes` (they readmit tunnel and container interfaces).
    pub fn set_extra_prefixes(&self, extra: Vec<IpPrefix>) {
        *self.shared.extra.write().unwrap_or_else(|p| p.into_inner()) = extra;
    }

    /// The interface addresses that count for local scope, as of the last change.
    pub fn interfaces(&self) -> Vec<IfaceAddr> {
        let extra = self.shared.extra.read().unwrap_or_else(|p| p.into_inner());
        let all = self.shared.all.read().unwrap_or_else(|p| p.into_inner());
        iface::filter_interfaces(&all, &extra)
    }

    /// The on-link prefixes of [`NetworkMonitor::interfaces`].
    pub fn prefixes(&self) -> Vec<IpPrefix> {
        let extra = self.shared.extra.read().unwrap_or_else(|p| p.into_inner());
        let all = self.shared.all.read().unwrap_or_else(|p| p.into_inner());
        iface::local_prefixes(&all, &extra)
    }
}

impl Drop for NetworkMonitor {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

async fn run(
    shared: Arc<Shared>,
    on_change: impl Fn(NetworkEvent),
    mut stop: tokio::sync::oneshot::Receiver<()>,
    ready: std::sync::mpsc::SyncSender<std::io::Result<()>>,
) {
    let (mut conn, _handle, mut messages) = match rtnetlink::new_connection() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR;
    if let Err(e) = conn
        .socket_mut()
        .socket_mut()
        .bind(&SocketAddr::new(0, groups))
    {
        let _ = ready.send(Err(e));
        return;
    }
    let _ = ready.send(Ok(()));
    let conn_task = tokio::spawn(conn);
    let mut deb = Debouncer::new(QUIET, MAX_WAIT);
    loop {
        let sleep = match deb.deadline() {
            Some(d) => tokio::time::sleep_until(d.into()),
            None => tokio::time::sleep(Duration::from_secs(3600)),
        };
        tokio::select! {
            _ = &mut stop => break,
            m = messages.next() => match m {
                Some(_) => deb.event(Instant::now()),
                None => {
                    tracing::warn!("netlink stream ended; network monitoring stopped");
                    break;
                }
            },
            () = sleep => {
                if deb.poll(Instant::now()) {
                    match iface::system_interfaces() {
                        Ok(v) => *shared.all.write().unwrap_or_else(|p| p.into_inner()) = v,
                        Err(e) => tracing::warn!(error = %e, "could not read interfaces"),
                    }
                    on_change(NetworkEvent::Changed);
                }
            }
        }
    }
    conn_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_trailing_and_max_wait() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut d = Debouncer::new(ms(400), ms(1500));
        assert_eq!(d.deadline(), None);
        assert!(!d.poll(t));
        d.event(t);
        d.event(t + ms(100));
        assert!(!d.poll(t + ms(499)));
        assert!(d.poll(t + ms(500)));
        assert!(!d.poll(t + ms(900)), "fires once per burst");
        // A burst that never goes quiet still fires at max_wait after its first message.
        let mut d = Debouncer::new(ms(400), ms(1500));
        for i in 0..20 {
            d.event(t + ms(i * 100));
        }
        assert_eq!(d.deadline(), Some(t + ms(1500)));
        assert!(d.poll(t + ms(1500)));
        d.event(t + ms(2000));
        assert_eq!(d.deadline(), Some(t + ms(2400)));
    }

    #[test]
    fn windows_are_well_below_the_reconnect_target() {
        assert!(MAX_WAIT + QUIET < Duration::from_secs(5));
    }

    /// Start the monitor, change an address on a dummy interface, expect one event. Needs
    /// `CAP_NET_ADMIN` and `ip`: run only in a disposable network namespace or container
    /// (`docker run --cap-add NET_ADMIN ... --ignored real_netlink_change`), never on the host.
    #[test]
    #[ignore = "changes network config: only inside a disposable container"]
    fn real_netlink_change() {
        let (tx, rx) = std::sync::mpsc::channel();
        let m = NetworkMonitor::start(move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let ip = |args: &[&str]| {
            assert!(
                std::process::Command::new("ip")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        ip(&["link", "add", "nbtest0", "type", "dummy"]);
        ip(&["link", "set", "nbtest0", "up"]);
        ip(&["addr", "add", "192.0.2.7/24", "dev", "nbtest0"]);
        let start = Instant::now();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            NetworkEvent::Changed
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(
            m.interfaces().iter().any(|a| a.name == "nbtest0"),
            "{:?}",
            m.interfaces()
        );
        // The burst produced exactly one event.
        assert!(rx.recv_timeout(Duration::from_millis(1000)).is_err());
        ip(&["addr", "del", "192.0.2.7/24", "dev", "nbtest0"]);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            NetworkEvent::Changed
        );
        ip(&["link", "del", "nbtest0"]);
    }
}

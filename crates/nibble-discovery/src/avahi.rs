// SPDX-License-Identifier: GPL-3.0-or-later
//! The Avahi D-Bus backend (ADR 0005): used when `mdns-sd` cannot bind UDP 5353
//! because `avahi-daemon` runs with `disallow-other-stacks=yes`.
//!
//! - Advertise: `Server.EntryGroupNew`, then per eligible interface `AddService` (instance =
//!   current tag, `_nibble._udp`, TXT `v=1`) with the **SRV host `<tag>.local`**, plus `AddAddress`
//!   for that host with each local-scope address (flag `NO_REVERSE`, so Avahi's own reverse
//!   record of the address is not contested), then `Commit`. So the rotating tag host of 06 §6.1
//!   is achieved with Avahi too (SR1-15). What stays visible is Avahi's own announcement of the
//!   system host name and its addresses, which an app cannot suppress; the tag host therefore
//!   does not hide the device from an observer on the segment.
//! - Rotation (epoch change, address change): a new group is committed first, then the old one is
//!   freed (goodbye), like the `mdns-sd` backend. Name collisions (group state `COLLISION`)
//!   re-register as `<tag> (n)` on host `<tag>-n.local`, which still matches (06 §6.3).
//! - Browse: `ServiceBrowserNew` + one `ServiceResolverNew` per (interface, protocol, name); the
//!   found addresses of an instance go through the shared [`Resolver`] (tag match, local-scope
//!   filter). Interfaces follow the same policy as the `mdns-sd` backend.
//! - Daemon restarts: `NameOwnerChanged` on `org.freedesktop.Avahi` and server `StateChanged` drop
//!   our objects and register and browse again once the server runs.
//!
//! The D-Bus work runs on a private thread with a current-thread runtime; the trait methods are
//! synchronous and wait for the result.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use nibble_crypto::{DiscTag, IpPrefix, disc_tag, epoch_of};
use tokio::sync::mpsc;
use zbus::message::Type as MsgType;
use zbus::{Connection, MatchRule, Message, MessageStream, OwnedObjectPath};

use crate::backend::{Advertisement, DiscoveryBackend, DiscoveryError, DiscoveryEvent, EventSink};
use crate::matcher::PeerDiscKeys;
use crate::netif::{self, OwnAddr};
use crate::pairing::{PairingAdvertisement, PairingDevice};
use crate::resolver::{RawEvent, Resolver};

const AVAHI: &str = "org.freedesktop.Avahi";
const IF_SERVER: &str = "org.freedesktop.Avahi.Server";
const IF_GROUP: &str = "org.freedesktop.Avahi.EntryGroup";
const IF_BROWSER: &str = "org.freedesktop.Avahi.ServiceBrowser";
const IF_RESOLVER: &str = "org.freedesktop.Avahi.ServiceResolver";
/// The DNS-SD service type without the domain (Avahi adds `local`).
const TYPE: &str = "_nibble._udp";
/// The same for devices that show a code (06 §6.7).
const PAIR_TYPE: &str = "_nibble-pair._udp";
const UNSPEC: i32 = -1;
const PROTO_INET: i32 = 0;
const PROTO_INET6: i32 = 1;
/// `AVAHI_PUBLISH_NO_REVERSE`: do not publish a reverse record for our host's address.
const PUBLISH_NO_REVERSE: u32 = 16;
/// `AvahiServerState`: running.
const SERVER_RUNNING: i32 = 2;
/// `AvahiEntryGroupState`.
const GROUP_COLLISION: i32 = 3;
const GROUP_FAILURE: i32 = 4;
/// Bounds on what a hostile LAN can make us track.
const MAX_ENTRIES: usize = 256;
const MAX_PAIR_ENTRIES: usize = 64;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_SECS: u64 = 10;
const MAX_COLLISIONS: u32 = 5;

/// Settings of the backend.
#[derive(Debug, Clone, Default)]
pub struct AvahiConfig {
    /// Also advertise and browse over IPv6 (default off, like the `mdns-sd` backend).
    pub ipv6: bool,
    /// The user's extra local-scope prefixes (03 §3.1).
    pub extra_local_prefixes: Vec<IpPrefix>,
    /// Use only the interfaces with these names (empty: all except the excluded kinds).
    pub only_interfaces: Vec<String>,
    /// Bus address to use instead of the system bus (tests with a private `dbus-daemon`).
    pub bus_address: Option<String>,
    /// Addresses to announce instead of the OS's (unit tests with a fake Avahi).
    #[cfg(test)]
    pub(crate) fixed_addrs: Option<Vec<OwnAddr>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn system_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn backend_err(e: impl std::fmt::Display) -> DiscoveryError {
    DiscoveryError::Backend(format!("avahi: {e}"))
}

/// Instance name and SRV host for registration attempt `attempt` (0 = plain, n = after n
/// collisions). Both keep the 16-character tag as the prefix (06 §6.3).
fn names_for(tag: &str, attempt: u32) -> (String, String) {
    if attempt == 0 {
        (tag.to_owned(), format!("{tag}.local"))
    } else {
        (
            format!("{} ({})", tag, attempt + 1),
            format!("{}-{}.local", tag, attempt + 1),
        )
    }
}

/// The TXT record: exactly one string, `v=1` (06 §6.1).
fn txt() -> Vec<Vec<u8>> {
    vec![b"v=1".to_vec()]
}

/// A resolved address as a socket address, or `None` if it is not usable under `ipv6`.
fn socket_addr(address: &str, port: u16, iface: i32, ipv6: bool) -> Option<SocketAddr> {
    let ip: IpAddr = address.parse().ok()?;
    match ip {
        IpAddr::V4(_) => Some(SocketAddr::new(ip, port)),
        IpAddr::V6(a) if ipv6 => {
            let scope = if is_link_local(&a) {
                u32::try_from(iface).unwrap_or(0)
            } else {
                0
            };
            Some(SocketAddr::V6(SocketAddrV6::new(a, port, 0, scope)))
        }
        IpAddr::V6(_) => None,
    }
}

fn is_link_local(a: &Ipv6Addr) -> bool {
    a.is_unicast_link_local()
}

struct Shared {
    resolver: Resolver,
}

enum Cmd {
    Advertise(Advertisement, u64, Reply),
    StopAdvertising(Reply),
    Browse(Reply),
    StopBrowse(Reply),
    AdvertisePairing(Option<PairingAdvertisement>, Reply),
    BrowsePairing(bool, Reply),
    Tick(u64, Reply),
    Shutdown(Reply),
}

type Reply = std_mpsc::Sender<Result<(), DiscoveryError>>;

/// The Avahi D-Bus backend.
pub struct AvahiBackend {
    tx: mpsc::UnboundedSender<Cmd>,
    shared: Arc<Mutex<Shared>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AvahiBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AvahiBackend").finish_non_exhaustive()
    }
}

impl AvahiBackend {
    /// Connect to Avahi. Fails with [`DiscoveryError::Backend`] if there is no D-Bus or
    /// `avahi-daemon` is not running.
    pub fn new(cfg: AvahiConfig, sink: EventSink) -> Result<Self, DiscoveryError> {
        Self::with_clock(cfg, sink, Arc::new(system_now))
    }

    /// Like [`new`](Self::new) with an explicit clock (unix seconds) for tag matching.
    pub fn with_clock(
        cfg: AvahiConfig,
        sink: EventSink,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Result<Self, DiscoveryError> {
        let mut resolver = Resolver::new();
        resolver.set_scope(Vec::new(), cfg.extra_local_prefixes.clone());
        let shared = Arc::new(Mutex::new(Shared { resolver }));
        let (tx, rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("nibble-avahi".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(backend_err(e)));
                        return;
                    }
                };
                rt.block_on(async move {
                    match Worker::connect(cfg, sink, sh, clock).await {
                        Ok((mut w, sig, owner)) => {
                            let _ = ready_tx.send(Ok(()));
                            w.run(rx, sig, owner).await;
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                });
            })
            .map_err(backend_err)?;
        match ready_rx.recv_timeout(REPLY_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                tx,
                shared,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(backend_err("timed out connecting to the D-Bus")),
        }
    }

    fn request(&self, mk: impl FnOnce(Reply) -> Cmd) -> Result<(), DiscoveryError> {
        let (r_tx, r_rx) = std_mpsc::channel();
        self.tx
            .send(mk(r_tx))
            .map_err(|_| backend_err("backend thread has ended"))?;
        r_rx.recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| backend_err("no answer from the backend thread"))?
    }
}

impl DiscoveryBackend for AvahiBackend {
    fn set_peers(&mut self, peers: Vec<PeerDiscKeys>) {
        lock(&self.shared).resolver.set_peers(peers);
    }

    fn advertise(&mut self, adv: Advertisement, now_unix: u64) -> Result<(), DiscoveryError> {
        self.request(|r| Cmd::Advertise(adv, now_unix, r))
    }

    fn stop_advertising(&mut self) {
        let _ = self.request(Cmd::StopAdvertising);
    }

    fn browse(&mut self) -> Result<(), DiscoveryError> {
        self.request(Cmd::Browse)
    }

    fn stop_browse(&mut self) {
        let _ = self.request(Cmd::StopBrowse);
    }

    fn advertise_pairing(
        &mut self,
        adv: Option<PairingAdvertisement>,
    ) -> Result<(), DiscoveryError> {
        self.request(|r| Cmd::AdvertisePairing(adv, r))
    }

    fn browse_pairing(&mut self, on: bool) -> Result<(), DiscoveryError> {
        self.request(|r| Cmd::BrowsePairing(on, r))
    }

    fn tick(&mut self, now_unix: u64) -> Result<(), DiscoveryError> {
        self.request(|r| Cmd::Tick(now_unix, r))
    }

    fn stop(&mut self) {
        let _ = self.request(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AvahiBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Our registration: one entry group.
struct Group {
    path: String,
    epoch: u64,
    addrs: Vec<OwnAddr>,
}

/// `(interface, protocol, instance name, service type)` of a browsed service.
type Key = (i32, i32, String, &'static str);

struct Entry {
    /// Object path of the live `ServiceResolver`, if any.
    resolver: Option<String>,
    /// Unix time to create the resolver again after a failure.
    retry_at: u64,
    addrs: Vec<SocketAddr>,
    /// Kept for `_nibble-pair._udp` only.
    txt: Vec<Vec<u8>>,
}

struct Worker {
    conn: Connection,
    cfg: AvahiConfig,
    sink: EventSink,
    shared: Arc<Mutex<Shared>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The Avahi server is running (state 2); registrations wait for it.
    up: bool,
    adv: Option<Advertisement>,
    group: Option<Group>,
    /// Collisions so far for the current epoch.
    attempt: u32,
    /// Do not try to register again before this time (unix seconds).
    retry_register_at: u64,
    browsing: bool,
    browser: Option<String>,
    pair_adv: Option<PairingAdvertisement>,
    pair_group: Option<Group>,
    retry_pair_at: u64,
    pair_browsing: bool,
    pair_browser: Option<String>,
    entries: HashMap<Key, Entry>,
}

impl Worker {
    async fn connect(
        cfg: AvahiConfig,
        sink: EventSink,
        shared: Arc<Mutex<Shared>>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Result<(Self, MessageStream, MessageStream), DiscoveryError> {
        let conn = match &cfg.bus_address {
            Some(a) => zbus::connection::Builder::address(a.as_str())
                .build()
                .await
                .map_err(backend_err)?,
            None => Connection::system().await.map_err(backend_err)?,
        };
        let sig_rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .sender(AVAHI)
            .build()
            .map_err(backend_err)?;
        let owner_rule = MatchRule::builder()
            .msg_type(MsgType::Signal)
            .sender("org.freedesktop.DBus")
            .interface("org.freedesktop.DBus")
            .member("NameOwnerChanged")
            .arg(0, AVAHI)
            .build()
            .map_err(backend_err)?;
        let sig = MessageStream::for_match_rule(sig_rule, &conn, None)
            .await
            .map_err(backend_err)?;
        let owner = MessageStream::for_match_rule(owner_rule, &conn, None)
            .await
            .map_err(backend_err)?;
        let mut w = Self {
            conn,
            cfg,
            sink,
            shared,
            clock,
            up: false,
            adv: None,
            group: None,
            attempt: 0,
            retry_register_at: 0,
            browsing: false,
            browser: None,
            pair_adv: None,
            pair_group: None,
            retry_pair_at: 0,
            pair_browsing: false,
            pair_browser: None,
            entries: HashMap::new(),
        };
        let has_owner: bool = w
            .call_bus("NameHasOwner", &(AVAHI,))
            .await
            .map_err(backend_err)?
            .body()
            .deserialize()
            .map_err(backend_err)?;
        if !has_owner {
            return Err(backend_err("avahi-daemon is not running"));
        }
        w.up = w.server_running().await;
        Ok((w, sig, owner))
    }

    async fn call_bus<B>(&self, member: &str, body: &B) -> zbus::Result<Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                member,
                body,
            )
            .await
    }

    async fn call<B>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
    ) -> Result<Message, DiscoveryError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let fut = self
            .conn
            .call_method(Some(AVAHI), path, Some(iface), member, body);
        match tokio::time::timeout(CALL_TIMEOUT, fut).await {
            Ok(Ok(m)) => Ok(m),
            Ok(Err(e)) => Err(backend_err(format!("{member}: {e}"))),
            Err(_) => Err(backend_err(format!("{member}: timed out"))),
        }
    }

    async fn call_path<B>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
    ) -> Result<String, DiscoveryError>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let m = self.call(path, iface, member, body).await?;
        let p: OwnedObjectPath = m.body().deserialize().map_err(backend_err)?;
        Ok(p.as_str().to_owned())
    }

    async fn server_running(&self) -> bool {
        match self.call("/", IF_SERVER, "GetState", &()).await {
            Ok(m) => m
                .body()
                .deserialize::<i32>()
                .is_ok_and(|s| s == SERVER_RUNNING),
            Err(_) => false,
        }
    }

    async fn run(
        &mut self,
        mut rx: mpsc::UnboundedReceiver<Cmd>,
        mut sig: MessageStream,
        mut owner: MessageStream,
    ) {
        loop {
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    None => { self.shutdown().await; break; }
                    Some(Cmd::Shutdown(r)) => {
                        self.shutdown().await;
                        let _ = r.send(Ok(()));
                        break;
                    }
                    Some(c) => self.on_cmd(c).await,
                },
                Some(Ok(m)) = sig.next() => self.on_signal(&m).await,
                Some(Ok(m)) = owner.next() => self.on_owner(&m).await,
                else => break,
            }
        }
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Advertise(adv, now, r) => {
                let epoch = epoch_of(now);
                let same = self
                    .adv
                    .as_ref()
                    .is_some_and(|a| a.key == adv.key && a.port == adv.port)
                    && self.group.as_ref().is_some_and(|g| g.epoch == epoch);
                self.adv = Some(adv);
                let res = if same {
                    Ok(())
                } else {
                    self.attempt = 0;
                    self.retry_register_at = 0;
                    self.register(epoch).await
                };
                let _ = r.send(res);
            }
            Cmd::StopAdvertising(r) => {
                self.adv = None;
                self.drop_group().await;
                let _ = r.send(Ok(()));
            }
            Cmd::Browse(r) => {
                self.browsing = true;
                let res = if self.up && self.browser.is_none() {
                    self.start_browser(TYPE).await
                } else {
                    Ok(())
                };
                let _ = r.send(res);
            }
            Cmd::StopBrowse(r) => {
                self.browsing = false;
                self.stop_browser(TYPE).await;
                let _ = r.send(Ok(()));
            }
            Cmd::AdvertisePairing(adv, r) => {
                let res = if self.pair_adv == adv {
                    Ok(())
                } else {
                    self.pair_adv = adv;
                    self.register_pairing().await
                };
                let _ = r.send(res);
            }
            Cmd::BrowsePairing(on, r) => {
                let res = if !on {
                    self.pair_browsing = false;
                    self.stop_browser(PAIR_TYPE).await;
                    Ok(())
                } else {
                    self.pair_browsing = true;
                    if self.up && self.pair_browser.is_none() {
                        self.start_browser(PAIR_TYPE).await
                    } else {
                        Ok(())
                    }
                };
                let _ = r.send(res);
            }
            Cmd::Tick(now, r) => {
                let res = self.tick(now).await;
                let _ = r.send(res);
            }
            Cmd::Shutdown(_) => {}
        }
    }

    async fn tick(&mut self, now: u64) -> Result<(), DiscoveryError> {
        self.resolve_pending(now).await;
        if self.up
            && self.pair_adv.is_some()
            && match &self.pair_group {
                None => now >= self.retry_pair_at,
                Some(g) => g.addrs != self.addrs(),
            }
        {
            self.register_pairing().await?;
        }
        if self.adv.is_none() || !self.up {
            return Ok(());
        }
        let epoch = epoch_of(now);
        let due = match &self.group {
            None => now >= self.retry_register_at,
            Some(g) => g.epoch != epoch || g.addrs != self.addrs(),
        };
        if due {
            self.attempt = 0;
            self.register(epoch).await
        } else {
            Ok(())
        }
    }

    fn addrs(&self) -> Vec<OwnAddr> {
        #[cfg(test)]
        if let Some(a) = &self.cfg.fixed_addrs {
            return a.clone();
        }
        netif::own_addrs(
            &self.cfg.only_interfaces,
            self.cfg.ipv6,
            &self.cfg.extra_local_prefixes,
        )
    }

    // ------------------------------------------------------------------ advertising

    async fn register(&mut self, epoch: u64) -> Result<(), DiscoveryError> {
        let Some(adv) = self.adv.clone() else {
            return Ok(());
        };
        if !self.up {
            // Registered when the server reaches the running state.
            return Ok(());
        }
        let addrs = self.addrs();
        if addrs.is_empty() {
            // No usable network: nothing to announce; tick retries after an address change.
            self.drop_group().await;
            return Ok(());
        }
        let tag = disc_tag(&adv.key, epoch).to_string();
        let (name, host) = names_for(&tag, self.attempt);
        let path = self.call_path("/", IF_SERVER, "EntryGroupNew", &()).await?;
        match self
            .fill_group(&path, TYPE, &name, &host, adv.port, txt(), &addrs)
            .await
        {
            Ok(()) => {
                // Goodbye for the previous registration after the new one is out.
                let old = self.group.replace(Group { path, epoch, addrs });
                if let Some(old) = old {
                    self.free_group(&old.path).await;
                }
                Ok(())
            }
            Err(e) => {
                self.free_group(&path).await;
                self.retry_register_at = (self.clock)() + RETRY_SECS;
                Err(e)
            }
        }
    }

    /// Announce the window with a code, or stop. There is no renaming after a collision: the
    /// name is random, so only an attacker causes one; [`Self::tick`] tries again.
    async fn register_pairing(&mut self) -> Result<(), DiscoveryError> {
        if let Some(g) = self.pair_group.take() {
            self.free_group(&g.path).await;
        }
        let Some(adv) = self.pair_adv.clone() else {
            return Ok(());
        };
        let addrs = self.addrs();
        if !self.up || addrs.is_empty() {
            return Ok(());
        }
        let (name, host) = names_for(adv.instance.as_str(), 0);
        let txt = adv
            .txt()
            .iter()
            .map(|(k, v)| format!("{k}={v}").into_bytes())
            .collect();
        let path = self.call_path("/", IF_SERVER, "EntryGroupNew", &()).await?;
        let r = self
            .fill_group(&path, PAIR_TYPE, &name, &host, adv.port, txt, &addrs)
            .await;
        if r.is_ok() {
            self.pair_group = Some(Group {
                path,
                epoch: 0,
                addrs,
            });
        } else {
            self.free_group(&path).await;
            self.retry_pair_at = (self.clock)() + RETRY_SECS;
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    async fn fill_group(
        &self,
        path: &str,
        service: &str,
        name: &str,
        host: &str,
        port: u16,
        txt: Vec<Vec<u8>>,
        addrs: &[OwnAddr],
    ) -> Result<(), DiscoveryError> {
        let proto = if self.cfg.ipv6 { UNSPEC } else { PROTO_INET };
        let mut ifaces: Vec<i32> = addrs
            .iter()
            .map(|a| {
                a.index
                    .and_then(|i| i32::try_from(i).ok())
                    .unwrap_or(UNSPEC)
            })
            .collect();
        ifaces.sort_unstable();
        ifaces.dedup();
        for iface in ifaces {
            self.call(
                path,
                IF_GROUP,
                "AddService",
                &(iface, proto, 0u32, name, service, "", host, port, &txt),
            )
            .await?;
        }
        for a in addrs {
            let iface = a
                .index
                .and_then(|i| i32::try_from(i).ok())
                .unwrap_or(UNSPEC);
            let p = if a.ip.is_ipv4() {
                PROTO_INET
            } else {
                PROTO_INET6
            };
            self.call(
                path,
                IF_GROUP,
                "AddAddress",
                &(iface, p, PUBLISH_NO_REVERSE, host, a.ip.to_string()),
            )
            .await?;
        }
        self.call(path, IF_GROUP, "Commit", &()).await?;
        Ok(())
    }

    async fn free_group(&self, path: &str) {
        let _ = self.call(path, IF_GROUP, "Free", &()).await;
    }

    async fn drop_group(&mut self) {
        if let Some(g) = self.group.take() {
            self.free_group(&g.path).await;
        }
    }

    // ------------------------------------------------------------------ browsing

    async fn start_browser(&mut self, service: &'static str) -> Result<(), DiscoveryError> {
        let proto = if self.cfg.ipv6 { UNSPEC } else { PROTO_INET };
        let path = self
            .call_path(
                "/",
                IF_SERVER,
                "ServiceBrowserNew",
                &(UNSPEC, proto, service, "", 0u32),
            )
            .await?;
        *self.browser_of(service) = Some(path);
        Ok(())
    }

    fn browser_of(&mut self, service: &str) -> &mut Option<String> {
        if service == PAIR_TYPE {
            &mut self.pair_browser
        } else {
            &mut self.browser
        }
    }

    /// The service type a browser object is for.
    fn service_of(&self, path: &str) -> Option<&'static str> {
        if self.browser.as_deref() == Some(path) {
            Some(TYPE)
        } else if self.pair_browser.as_deref() == Some(path) {
            Some(PAIR_TYPE)
        } else {
            None
        }
    }

    async fn stop_browser(&mut self, service: &str) {
        if let Some(b) = self.browser_of(service).take() {
            let _ = self.call(&b, IF_BROWSER, "Free", &()).await;
        }
        let entries: Vec<Entry> = self
            .entries
            .extract_if(|k, _| k.3 == service)
            .map(|(_, e)| e)
            .collect();
        for e in entries {
            if let Some(r) = e.resolver {
                let _ = self.call(&r, IF_RESOLVER, "Free", &()).await;
            }
        }
    }

    async fn start_resolver(&mut self, key: &Key) {
        let (iface, proto, name, service) = key;
        let path = self
            .call_path(
                "/",
                IF_SERVER,
                "ServiceResolverNew",
                &(*iface, *proto, name.as_str(), *service, "", *proto, 0u32),
            )
            .await;
        let now = (self.clock)();
        if let Some(e) = self.entries.get_mut(key) {
            match path {
                Ok(p) => e.resolver = Some(p),
                Err(_) => {
                    e.resolver = None;
                    e.retry_at = now + RETRY_SECS;
                }
            }
        }
    }

    async fn resolve_pending(&mut self, now: u64) {
        if !self.up {
            return;
        }
        let due: Vec<Key> = self
            .entries
            .iter()
            .filter(|(_, e)| e.resolver.is_none() && now >= e.retry_at)
            .map(|(k, _)| k.clone())
            .collect();
        for k in due {
            self.start_resolver(&k).await;
        }
    }

    /// Hand an observation to the shared resolver and on to the sink.
    fn emit(&self, ev: RawEvent) {
        let out = {
            let mut g = lock(&self.shared);
            g.resolver.set_scope(
                netif::on_link_prefixes(),
                self.cfg.extra_local_prefixes.clone(),
            );
            g.resolver.process(ev, (self.clock)())
        };
        if let Some(out) = out {
            (self.sink)(out);
        }
    }

    /// A service of `_nibble-pair._udp` changed.
    fn emit_pairing(&self, name: &str, txt: &[Vec<u8>], addrs: Vec<SocketAddr>) {
        let get = |k: &str| {
            txt.iter().find_map(|s| {
                let i = s.iter().position(|b| *b == b'=')?;
                s[..i]
                    .eq_ignore_ascii_case(k.as_bytes())
                    .then(|| &s[i + 1..])
            })
        };
        let Some(d) = PairingDevice::parse(name, get, addrs) else {
            return;
        };
        let out = {
            let mut g = lock(&self.shared);
            g.resolver.set_scope(
                netif::on_link_prefixes(),
                self.cfg.extra_local_prefixes.clone(),
            );
            g.resolver.pairing_found(d)
        };
        if let Some(out) = out {
            (self.sink)(out);
        }
    }

    fn emit_lost(&self, name: String, service: &str) {
        if service != PAIR_TYPE {
            self.emit(RawEvent::Lost { instance: name });
        } else if let Some(instance) = DiscTag::from_instance_name(&name) {
            (self.sink)(DiscoveryEvent::PairingLost { instance });
        }
    }

    fn emit_resolved(&self, name: &str, service: &str) {
        let mut addrs: Vec<SocketAddr> = Vec::new();
        let mut txt: &[Vec<u8>] = &[];
        for ((_, _, n, s), e) in &self.entries {
            if n == name && *s == service {
                if !e.txt.is_empty() {
                    txt = &e.txt;
                }
                for a in &e.addrs {
                    if !addrs.contains(a) {
                        addrs.push(*a);
                    }
                }
            }
        }
        if service == PAIR_TYPE {
            self.emit_pairing(name, txt, addrs);
        } else if !addrs.is_empty() {
            self.emit(RawEvent::Resolved {
                instance: name.to_owned(),
                addrs,
            });
        }
    }

    async fn forget_all(&mut self) {
        let gone: Vec<Key> = self.entries.drain().map(|(k, _)| k).collect();
        for k in gone {
            self.emit_lost(k.2, k.3);
        }
    }

    // ------------------------------------------------------------------ signals

    async fn on_owner(&mut self, m: &Message) {
        let Ok((_name, _old, new)) = m.body().deserialize::<(String, String, String)>() else {
            return;
        };
        if new.is_empty() {
            // The daemon went away: its objects are gone.
            tracing::info!("avahi-daemon went away; waiting for it");
            self.up = false;
            self.group = None;
            self.pair_group = None;
            self.browser = None;
            self.pair_browser = None;
            self.forget_all().await;
        } else {
            tracing::info!("avahi-daemon is (back) on the bus");
            self.up = self.server_running().await;
            if self.up {
                self.on_running().await;
            }
        }
    }

    /// The server runs: register and browse again, whatever was lost.
    async fn on_running(&mut self) {
        if self.adv.is_some() && self.group.is_none() {
            let epoch = epoch_of((self.clock)());
            self.attempt = 0;
            if let Err(e) = self.register(epoch).await {
                tracing::warn!("avahi: register after server start failed: {e}");
            }
        }
        if self.pair_adv.is_some()
            && self.pair_group.is_none()
            && let Err(e) = self.register_pairing().await
        {
            tracing::warn!("avahi: register after server start failed: {e}");
        }
        for (on, service) in [(self.browsing, TYPE), (self.pair_browsing, PAIR_TYPE)] {
            if on
                && self.browser_of(service).is_none()
                && let Err(e) = self.start_browser(service).await
            {
                tracing::warn!("avahi: browse after server start failed: {e}");
            }
        }
    }

    async fn on_signal(&mut self, m: &Message) {
        let h = m.header();
        let (Some(path), Some(iface), Some(member)) = (h.path(), h.interface(), h.member()) else {
            return;
        };
        let (path, iface, member) = (path.as_str().to_owned(), iface.as_str(), member.as_str());
        match (iface, member) {
            (IF_SERVER, "StateChanged") => {
                let Ok((state, _err)) = m.body().deserialize::<(i32, String)>() else {
                    return;
                };
                if state == SERVER_RUNNING {
                    self.up = true;
                    self.on_running().await;
                } else if self.up {
                    // Host name collision or restart in progress: Avahi resets our entries.
                    self.up = false;
                    for g in [self.group.take(), self.pair_group.take()]
                        .into_iter()
                        .flatten()
                    {
                        self.free_group(&g.path).await;
                    }
                }
            }
            (IF_GROUP, "StateChanged") => {
                let Ok((state, _err)) = m.body().deserialize::<(i32, String)>() else {
                    return;
                };
                if self.pair_group.as_ref().is_some_and(|g| g.path == path) {
                    if matches!(state, GROUP_COLLISION | GROUP_FAILURE) {
                        self.pair_group = None;
                        self.free_group(&path).await;
                        self.retry_pair_at = (self.clock)() + RETRY_SECS;
                    }
                    return;
                }
                if self.group.as_ref().is_none_or(|g| g.path != path) {
                    return;
                }
                if state == GROUP_COLLISION {
                    self.attempt += 1;
                    self.drop_group().await;
                    if self.attempt > MAX_COLLISIONS {
                        tracing::warn!("avahi: giving up after repeated name collisions");
                        self.retry_register_at = (self.clock)() + RETRY_SECS;
                        return;
                    }
                    let epoch = epoch_of((self.clock)());
                    if let Err(e) = self.register(epoch).await {
                        tracing::warn!("avahi: re-register after collision failed: {e}");
                    }
                } else if state == GROUP_FAILURE {
                    tracing::warn!("avahi: entry group failed; retrying later");
                    self.drop_group().await;
                    self.retry_register_at = (self.clock)() + RETRY_SECS;
                }
            }
            (IF_BROWSER, "ItemNew") => {
                let Some(service) = self.service_of(&path) else {
                    return;
                };
                let Ok((i, p, name, ..)) = m
                    .body()
                    .deserialize::<(i32, i32, String, String, String, u32)>()
                else {
                    return;
                };
                self.on_item_new((i, p, name, service)).await;
            }
            (IF_BROWSER, "ItemRemove") => {
                let Some(service) = self.service_of(&path) else {
                    return;
                };
                let Ok((i, p, name, ..)) = m
                    .body()
                    .deserialize::<(i32, i32, String, String, String, u32)>()
                else {
                    return;
                };
                self.on_item_remove((i, p, name, service)).await;
            }
            (IF_RESOLVER, "Found") => {
                let Ok((i, p, name, ty, _d, _host, _ap, address, port, txt, _fl)) =
                    m.body().deserialize::<(
                        i32,
                        i32,
                        String,
                        String,
                        String,
                        String,
                        i32,
                        String,
                        u16,
                        Vec<Vec<u8>>,
                        u32,
                    )>()
                else {
                    return;
                };
                let service = if ty == PAIR_TYPE { PAIR_TYPE } else { TYPE };
                let key = (i, p, name.clone(), service);
                let Some(e) = self.entries.get_mut(&key) else {
                    return;
                };
                if e.resolver.as_deref() != Some(path.as_str()) {
                    return;
                }
                if let Some(a) = socket_addr(&address, port, i, self.cfg.ipv6)
                    && !e.addrs.contains(&a)
                {
                    e.addrs.push(a);
                }
                if service == PAIR_TYPE {
                    e.txt = txt;
                }
                self.emit_resolved(&name, service);
            }
            (IF_RESOLVER, "Failure") => {
                // Avahi stops a resolver that timed out; look again later.
                let now = (self.clock)();
                for e in self.entries.values_mut() {
                    if e.resolver.as_deref() == Some(path.as_str()) {
                        e.resolver = None;
                        e.retry_at = now + RETRY_SECS;
                    }
                }
                let _ = self.call(&path, IF_RESOLVER, "Free", &()).await;
            }
            _ => {}
        }
    }

    fn index_ok(&self, iface: i32) -> bool {
        u32::try_from(iface).is_ok_and(|i| netif::index_ok(i, &self.cfg.only_interfaces))
    }

    async fn on_item_new(&mut self, key: Key) {
        let (iface, proto, ..) = key;
        #[cfg(test)]
        let ok_if = self.cfg.fixed_addrs.is_some() || self.index_ok(iface);
        #[cfg(not(test))]
        let ok_if = self.index_ok(iface);
        if !ok_if || (proto == PROTO_INET6 && !self.cfg.ipv6) {
            return;
        }
        let max = if key.3 == PAIR_TYPE {
            MAX_PAIR_ENTRIES
        } else {
            MAX_ENTRIES
        };
        if self.entries.contains_key(&key)
            || self.entries.keys().filter(|k| k.3 == key.3).count() >= max
        {
            return;
        }
        self.entries.insert(
            key.clone(),
            Entry {
                resolver: None,
                retry_at: 0,
                addrs: Vec::new(),
                txt: Vec::new(),
            },
        );
        self.start_resolver(&key).await;
    }

    async fn on_item_remove(&mut self, key: Key) {
        let Some(e) = self.entries.remove(&key) else {
            return;
        };
        if let Some(r) = e.resolver {
            let _ = self.call(&r, IF_RESOLVER, "Free", &()).await;
        }
        if self.entries.keys().any(|k| k.2 == key.2 && k.3 == key.3) {
            // Still announced on another interface.
            return;
        }
        self.emit_lost(key.2, key.3);
    }

    async fn shutdown(&mut self) {
        self.adv = None;
        self.drop_group().await;
        self.pair_adv = None;
        let _ = self.register_pairing().await;
        for service in [TYPE, PAIR_TYPE] {
            self.stop_browser(service).await;
        }
    }
}

#[cfg(test)]
#[path = "avahi_tests.rs"]
mod fake_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_the_tag_prefix() {
        assert_eq!(
            names_for("abcdefghijklmnop", 0),
            ("abcdefghijklmnop".into(), "abcdefghijklmnop.local".into())
        );
        let (n, h) = names_for("abcdefghijklmnop", 1);
        assert_eq!(n, "abcdefghijklmnop (2)");
        assert_eq!(h, "abcdefghijklmnop-2.local");
        assert!(n.starts_with("abcdefghijklmnop"));
    }

    #[test]
    fn txt_is_v1_only() {
        assert_eq!(txt(), vec![b"v=1".to_vec()]);
    }

    #[test]
    fn found_addresses() {
        assert_eq!(
            socket_addr("192.168.1.5", 4000, 2, false),
            Some("192.168.1.5:4000".parse().unwrap())
        );
        assert_eq!(socket_addr("fd00::1", 4000, 2, false), None);
        assert_eq!(
            socket_addr("fd00::1", 4000, 2, true),
            Some("[fd00::1]:4000".parse().unwrap())
        );
        let ll = socket_addr("fe80::1", 4000, 7, true).unwrap();
        match ll {
            SocketAddr::V6(a) => assert_eq!(a.scope_id(), 7),
            SocketAddr::V4(_) => panic!(),
        }
        assert_eq!(socket_addr("not an ip", 1, 1, true), None);
    }
}

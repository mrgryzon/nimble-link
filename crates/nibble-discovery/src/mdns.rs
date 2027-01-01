// SPDX-License-Identifier: GPL-3.0-or-later
//! The `mdns-sd` backend (Linux desktop, ADR 0005).
//!
//! - Service `_nibble._udp.local.`, instance name = the current tag, TXT `v=1` only, SRV host
//!   `<tag>.local.` (06 §6.1–6.2), re-registered under the new tag at each epoch boundary.
//! - Advertised on local-scope addresses of non-virtual interfaces only.
//! - Browsed instances go through the shared [`Resolver`] (tag matching over epochs -1/0/+1 and
//!   rotation overlaps, local-scope filtering).
//!
//! If UDP 5353 cannot be bound (Avahi with `disallow-other-stacks=yes`), [`MdnsBackend::new`]
//! fails with [`DiscoveryError::Bind`] and the core falls back to the Avahi D-Bus backend
//! (`AvahiBackend`, feature `avahi`, ADR 0005).

use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mdns_sd::{IfKind, IfPredicate, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use nibble_crypto::{DiscTag, IpPrefix, disc_tag, epoch_of, is_local_scope};

use crate::backend::{Advertisement, DiscoveryBackend, DiscoveryError, DiscoveryEvent, EventSink};
use crate::matcher::PeerDiscKeys;
use crate::netif::{self, on_link_prefixes};
use crate::pairing::{PAIRING_SERVICE_TYPE, PairingAdvertisement, PairingDevice};
use crate::resolver::{RawEvent, Resolver};

/// The DNS-SD service type (06 §6.1).
pub const SERVICE_TYPE: &str = "_nibble._udp.local.";

/// Settings of the backend.
#[derive(Debug, Clone, Default)]
pub struct MdnsConfig {
    /// Also advertise and browse over IPv6 (default off: IPv4 only keeps records small).
    pub ipv6: bool,
    /// The user's extra local-scope prefixes (03 §3.1, default empty).
    pub extra_local_prefixes: Vec<IpPrefix>,
    /// Use only the interfaces with these names (empty: all except the excluded kinds).
    pub only_interfaces: Vec<String>,
}

struct Shared {
    resolver: Resolver,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Registered {
    epoch: u64,
    fullname: String,
    addrs: Vec<IpAddr>,
}

/// The `mdns-sd` backend.
pub struct MdnsBackend {
    daemon: ServiceDaemon,
    cfg: MdnsConfig,
    sink: EventSink,
    shared: Arc<Mutex<Shared>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    adv: Option<Advertisement>,
    registered: Option<Registered>,
    browsing: bool,
    pairing: Option<PairingAdvertisement>,
    /// The name and addresses announced for it.
    pairing_registered: Option<(String, Vec<IpAddr>)>,
    pairing_browsing: bool,
}

impl std::fmt::Debug for MdnsBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdnsBackend")
            .field("cfg", &self.cfg)
            .field("advertising", &self.adv.is_some())
            .field("browsing", &self.browsing)
            .finish_non_exhaustive()
    }
}

fn system_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl MdnsBackend {
    /// Start the mDNS daemon. Fails with [`DiscoveryError::Bind`] if UDP 5353 cannot be bound.
    pub fn new(cfg: MdnsConfig, sink: EventSink) -> Result<Self, DiscoveryError> {
        Self::with_clock(cfg, sink, Arc::new(system_now))
    }

    /// Like [`new`](Self::new) with an explicit clock (unix seconds) for the browse thread.
    pub fn with_clock(
        cfg: MdnsConfig,
        sink: EventSink,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new().map_err(|e| DiscoveryError::Bind(e.to_string()))?;
        let be = |e: mdns_sd::Error| DiscoveryError::Backend(e.to_string());
        daemon.disable_interface(IfKind::LoopbackV4).map_err(be)?;
        daemon.disable_interface(IfKind::LoopbackV6).map_err(be)?;
        if !cfg.ipv6 {
            daemon.disable_interface(IfKind::IPv6).map_err(be)?;
        }
        let (only, extra) = (
            cfg.only_interfaces.clone(),
            cfg.extra_local_prefixes.clone(),
        );
        // Never run on virtual bridges or on interfaces whose address is not local scope.
        daemon
            .disable_interface(IfKind::Predicate(IfPredicate::new(move |i| {
                let ip = i.ip();
                let name_ok = netif::name_ok(&i.name, &only);
                let scope_ok = !ip.is_loopback() && is_local_scope(ip, &[], &extra);
                !(name_ok && scope_ok)
            })))
            .map_err(be)?;
        let mut resolver = Resolver::new();
        resolver.set_scope(Vec::new(), cfg.extra_local_prefixes.clone());
        Ok(Self {
            daemon,
            cfg,
            sink,
            shared: Arc::new(Mutex::new(Shared { resolver })),
            clock,
            adv: None,
            registered: None,
            browsing: false,
            pairing: None,
            pairing_registered: None,
            pairing_browsing: false,
        })
    }

    /// Addresses we announce (see [`netif::own_addrs`]).
    fn own_addrs(&self) -> Vec<IpAddr> {
        let mut v: Vec<IpAddr> = netif::own_addrs(
            &self.cfg.only_interfaces,
            self.cfg.ipv6,
            &self.cfg.extra_local_prefixes,
        )
        .into_iter()
        .map(|a| a.ip)
        .collect();
        v.sort();
        v.dedup();
        v
    }

    fn register(&mut self, epoch: u64) -> Result<(), DiscoveryError> {
        let Some(adv) = &self.adv else {
            return Ok(());
        };
        let addrs = self.own_addrs();
        if addrs.is_empty() {
            // No usable network: nothing to announce; tick retries after an address change.
            self.unregister_current();
            self.registered = None;
            return Ok(());
        }
        let tag = disc_tag(&adv.key, epoch).to_string();
        let host = format!("{tag}.local.");
        let props = [("v", "1")];
        let info = ServiceInfo::new(SERVICE_TYPE, &tag, &host, &addrs[..], adv.port, &props[..])
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        let fullname = info.get_fullname().to_owned();
        self.daemon
            .register(info)
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        // Goodbye for the previous registration after the new one is out (peers see the new
        // name first).
        self.unregister_current();
        self.registered = Some(Registered {
            epoch,
            fullname,
            addrs,
        });
        Ok(())
    }

    fn register_pairing(&mut self) -> Result<(), DiscoveryError> {
        let Some(adv) = self.pairing.clone() else {
            return Ok(());
        };
        let addrs = self.own_addrs();
        if addrs.is_empty() {
            self.unregister_pairing();
            return Ok(());
        }
        let (label, txt) = (adv.instance.to_string(), adv.txt());
        let host = format!("{label}.local.");
        let info = ServiceInfo::new(
            PAIRING_SERVICE_TYPE,
            &label,
            &host,
            &addrs[..],
            adv.port,
            &txt[..],
        )
        .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        let fullname = info.get_fullname().to_owned();
        // The same name registered again replaces the old records.
        self.daemon
            .register(info)
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        if self
            .pairing_registered
            .as_ref()
            .is_some_and(|(old, _)| *old != fullname)
        {
            self.unregister_pairing();
        }
        self.pairing_registered = Some((fullname, addrs));
        Ok(())
    }

    fn unregister_pairing(&mut self) {
        if let Some((name, _)) = self.pairing_registered.take()
            && let Ok(rx) = self.daemon.unregister(&name)
        {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }

    fn unregister_current(&mut self) {
        if let Some(old) = self.registered.take()
            && let Ok(rx) = self.daemon.unregister(&old.fullname)
        {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }
}

impl DiscoveryBackend for MdnsBackend {
    fn set_peers(&mut self, peers: Vec<PeerDiscKeys>) {
        lock(&self.shared).resolver.set_peers(peers);
    }

    fn advertise(&mut self, adv: Advertisement, now_unix: u64) -> Result<(), DiscoveryError> {
        let epoch = epoch_of(now_unix);
        let same = self
            .adv
            .as_ref()
            .is_some_and(|a| a.key == adv.key && a.port == adv.port)
            && self.registered.as_ref().is_some_and(|r| r.epoch == epoch);
        self.adv = Some(adv);
        if same { Ok(()) } else { self.register(epoch) }
    }

    fn stop_advertising(&mut self) {
        self.adv = None;
        self.unregister_current();
    }

    fn browse(&mut self) -> Result<(), DiscoveryError> {
        if self.browsing {
            return Ok(());
        }
        let rx = self
            .daemon
            .browse(SERVICE_TYPE)
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        self.browsing = true;
        let shared = self.shared.clone();
        let sink = self.sink.clone();
        let clock = self.clock.clone();
        let (ipv6, extra) = (self.cfg.ipv6, self.cfg.extra_local_prefixes.clone());
        std::thread::Builder::new()
            .name("nibble-mdns-browse".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    let raw = match ev {
                        ServiceEvent::ServiceResolved(r) => {
                            let instance = instance_of(&r.fullname);
                            let addrs = r
                                .addresses
                                .iter()
                                .filter_map(|a| socket_addr(a, r.port, ipv6))
                                .collect();
                            RawEvent::Resolved { instance, addrs }
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => RawEvent::Lost {
                            instance: instance_of(&fullname),
                        },
                        _ => continue,
                    };
                    let mut g = lock(&shared);
                    g.resolver.set_scope(on_link_prefixes(), extra.clone());
                    if let Some(out) = g.resolver.process(raw, clock()) {
                        drop(g);
                        sink(out);
                    }
                }
            })
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        Ok(())
    }

    fn stop_browse(&mut self) {
        if std::mem::take(&mut self.browsing) {
            // Ends the receiver, which ends the thread.
            let _ = self.daemon.stop_browse(SERVICE_TYPE);
        }
    }

    fn advertise_pairing(
        &mut self,
        adv: Option<PairingAdvertisement>,
    ) -> Result<(), DiscoveryError> {
        if self.pairing == adv {
            return Ok(());
        }
        self.pairing = adv;
        if self.pairing.is_none() {
            self.unregister_pairing();
        }
        self.register_pairing()
    }

    fn browse_pairing(&mut self, on: bool) -> Result<(), DiscoveryError> {
        if self.pairing_browsing == on {
            return Ok(());
        }
        self.pairing_browsing = on;
        if !on {
            let _ = self.daemon.stop_browse(PAIRING_SERVICE_TYPE);
            return Ok(());
        }
        let rx = self
            .daemon
            .browse(PAIRING_SERVICE_TYPE)
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        let (shared, sink) = (self.shared.clone(), self.sink.clone());
        let (ipv6, extra) = (self.cfg.ipv6, self.cfg.extra_local_prefixes.clone());
        std::thread::Builder::new()
            .name("nibble-mdns-pair".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    let out = match ev {
                        ServiceEvent::ServiceResolved(r) => {
                            let addrs = r
                                .addresses
                                .iter()
                                .filter_map(|a| socket_addr(a, r.port, ipv6))
                                .collect();
                            let txt = |k: &str| r.get_property_val(k).flatten();
                            PairingDevice::parse(&r.fullname, txt, addrs).and_then(|d| {
                                let mut g = lock(&shared);
                                g.resolver.set_scope(on_link_prefixes(), extra.clone());
                                g.resolver.pairing_found(d)
                            })
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            DiscTag::from_instance_name(&fullname)
                                .map(|instance| DiscoveryEvent::PairingLost { instance })
                        }
                        _ => None,
                    };
                    if let Some(e) = out {
                        sink(e);
                    }
                }
            })
            .map_err(|e| DiscoveryError::Backend(e.to_string()))?;
        Ok(())
    }

    fn tick(&mut self, now_unix: u64) -> Result<(), DiscoveryError> {
        if self.pairing.is_some()
            && self
                .pairing_registered
                .as_ref()
                .is_none_or(|(_, a)| *a != self.own_addrs())
        {
            self.register_pairing()?;
        }
        if self.adv.is_none() {
            return Ok(());
        }
        let epoch = epoch_of(now_unix);
        let due = match &self.registered {
            None => true,
            Some(r) => r.epoch != epoch || r.addrs != self.own_addrs(),
        };
        if due { self.register(epoch) } else { Ok(()) }
    }

    fn stop(&mut self) {
        self.stop_advertising();
        self.stop_browse();
        let _ = self.advertise_pairing(None);
        let _ = self.browse_pairing(false);
        if let Ok(rx) = self.daemon.shutdown() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

impl Drop for MdnsBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `<instance>._nibble._udp.local.` -> `<instance>` (instance may contain spaces and dots after
/// conflict renaming, so strip the known suffix rather than splitting on dots).
fn instance_of(fullname: &str) -> String {
    let suffix = format!(".{SERVICE_TYPE}");
    fullname
        .strip_suffix(&suffix)
        .unwrap_or(fullname)
        .to_owned()
}

fn socket_addr(a: &ScopedIp, port: u16, ipv6: bool) -> Option<SocketAddr> {
    match a {
        ScopedIp::V4(v4) => Some(SocketAddr::new(IpAddr::V4(*v4.addr()), port)),
        ScopedIp::V6(v6) if ipv6 => Some(SocketAddr::V6(SocketAddrV6::new(
            *v6.addr(),
            port,
            0,
            v6.scope_id().index,
        ))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_crypto::{DiscKey, Identity};
    use std::sync::mpsc;

    #[test]
    fn instance_names() {
        assert_eq!(
            instance_of("abcdefghijklmnop._nibble._udp.local."),
            "abcdefghijklmnop"
        );
        assert_eq!(
            instance_of("abcdefghijklmnop (2)._nibble._udp.local."),
            "abcdefghijklmnop (2)"
        );
        assert_eq!(instance_of("other"), "other");
    }

    /// Advertise and browse in one process and expect our own instance back. Ignored by default
    /// because it sends real multicast on every eligible interface of the host (a handful of
    /// packets) and needs 5353 to be bindable. Run it only inside a
    /// docker network, or deliberately on a LAN:
    /// `cargo test -p nibble-discovery -- --ignored mdns_roundtrip`.
    #[test]
    #[ignore = "sends multicast on the host's interfaces; see doc comment"]
    fn mdns_roundtrip() {
        let (tx, rx) = mpsc::channel();
        let sink: EventSink = Arc::new(move |e| {
            let _ = tx.send(e);
        });
        let mut be = MdnsBackend::new(MdnsConfig::default(), sink).unwrap();
        let key = DiscKey::generate();
        let peer = Identity::generate().device_id();
        be.set_peers(vec![PeerDiscKeys::new(peer, key.clone())]);
        be.browse().unwrap();
        be.advertise(Advertisement { key, port: 49321 }, system_now())
            .unwrap();
        let ev = rx.recv_timeout(Duration::from_secs(10)).expect("resolved");
        match ev {
            DiscoveryEvent::Resolved { peer: p, addrs, .. } => {
                assert_eq!(p, peer);
                assert!(addrs.iter().all(|a| a.port() == 49321));
            }
            other => panic!("{other:?}"),
        }
        be.stop();
    }

    /// The same for `_nibble-pair._udp`, with its end.
    #[test]
    #[ignore = "sends multicast on the host's interfaces; see mdns_roundtrip"]
    fn mdns_roundtrip_pairing() {
        let (tx, rx) = mpsc::channel();
        let sink: EventSink = Arc::new(move |e| {
            let _ = tx.send(e);
        });
        let mut be = MdnsBackend::new(MdnsConfig::default(), sink).unwrap();
        let adv = PairingAdvertisement {
            instance: DiscTag::random(),
            name: "Küche".into(),
            kind: "laptop".into(),
            port: 49322,
        };
        let wait = |what: &str| rx.recv_timeout(Duration::from_secs(10)).expect(what);
        be.browse_pairing(true).unwrap();
        for round in 0..2 {
            be.advertise_pairing(Some(adv.clone())).unwrap();
            match wait("found") {
                DiscoveryEvent::PairingFound(d) => {
                    assert_eq!((d.instance, d.name), (adv.instance, "Küche".into()));
                    assert_eq!(d.kind, "laptop");
                    assert!(d.addrs.iter().all(|a| a.port() == 49322));
                }
                other => panic!("{round}: {other:?}"),
            }
            be.advertise_pairing(None).unwrap();
            loop {
                match wait("lost") {
                    DiscoveryEvent::PairingFound(_) => {}
                    DiscoveryEvent::PairingLost { instance } => {
                        assert_eq!(instance, adv.instance);
                        break;
                    }
                    other => panic!("{round}: {other:?}"),
                }
            }
        }
        be.stop();
    }
}

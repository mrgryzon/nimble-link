// SPDX-License-Identifier: GPL-3.0-or-later
//! The address cache (06 §6.3–6.4, SR1-13): candidate addresses per peer.
//!
//! Rules:
//! - at most [`MAX_CANDIDATES_PER_PEER`] addresses per peer (and as many unbound manual ones);
//! - local scope only (nibble-crypto predicate with the on-link and extra prefixes), checked on
//!   insertion and again when candidates are read (a network change can end an on-link prefix);
//! - discovery and pairing only *add*: they never replace an address that has worked, and when
//!   the list is full of good entries a new discovered address is dropped;
//! - most recently successful first;
//! - discovery that yields a genuinely new address signals a backoff reset (03 §3.4 rule 6), at
//!   most once per [`BACKOFF_RESET_INTERVAL_SECS`] per peer.
//!
//! Time is a unix-seconds input.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::SocketAddr;

use nibble_crypto::{DeviceId, IpPrefix, is_local_scope};
use serde::{Deserialize, Serialize};

use crate::resolver::canonical;

/// Per-peer candidate bound (06 §6.3).
pub const MAX_CANDIDATES_PER_PEER: usize = 8;
/// Minimum spacing of discovery-triggered backoff resets per peer (03 §3.4 rule 6).
pub const BACKOFF_RESET_INTERVAL_SECS: u64 = 60;

/// Where an address came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddrSource {
    /// mDNS / NSD (untrusted hint).
    Discovered,
    /// Pairing URI addresses or the pairing connection's source address.
    Pairing,
    /// Learned from a successful session (dialed address, or the listener's remote address).
    Learned,
    /// Entered by the user; never evicted by other sources.
    Manual,
}

impl AddrSource {
    /// Eviction order among unproven entries: lower goes first.
    fn evict_rank(self) -> u8 {
        match self {
            AddrSource::Discovered => 0,
            AddrSource::Pairing => 1,
            AddrSource::Learned => 2,
            AddrSource::Manual => 3,
        }
    }
}

/// One cached address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAddress {
    /// The `ip:port`.
    pub addr: SocketAddr,
    /// First source that added it.
    pub source: AddrSource,
    /// When it was added (unix seconds).
    pub added: u64,
    /// Last successful session through this address.
    pub last_success: Option<u64>,
    /// Last failed attempt.
    pub last_failure: Option<u64>,
}

impl CachedAddress {
    fn failed_since_success(&self) -> bool {
        match (self.last_failure, self.last_success) {
            (Some(f), Some(s)) => f > s,
            (Some(_), None) => true,
            _ => false,
        }
    }

    /// Smaller sorts first: most recently successful, then not-failing, manual, newest.
    fn order_key(
        &self,
    ) -> (
        Reverse<Option<u64>>,
        bool,
        Reverse<bool>,
        Reverse<u64>,
        SocketAddrKey,
    ) {
        (
            Reverse(self.last_success),
            self.failed_since_success(),
            Reverse(self.source == AddrSource::Manual),
            Reverse(self.added),
            SocketAddrKey(self.addr),
        )
    }
}

/// Total order for tie-breaking (determinism).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketAddrKey(SocketAddr);
impl Ord for SocketAddrKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.0.ip(), self.0.port()).cmp(&(other.0.ip(), other.0.port()))
    }
}
impl PartialOrd for SocketAddrKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Why an address was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CacheError {
    /// Not local scope (03 §3.1): never dialed.
    #[error("address is not in local scope")]
    NotLocalScope,
    /// Port 0.
    #[error("invalid port")]
    InvalidPort,
    /// The list is full of manual addresses.
    #[error("too many manual addresses")]
    Full,
}

/// Result of [`AddressCache::add_discovered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddOutcome {
    /// Addresses that were not candidates before and are now.
    pub added: usize,
    /// The transport should reset this peer's reconnect backoff (03 §3.4 rule 6): at least one
    /// new address, and no reset was signalled for this peer in the last 60 s.
    pub backoff_reset: bool,
}

/// A user-entered address (`host:port`), before resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualAddress {
    /// A literal `ip:port` (IPv6 as `[addr]:port`, scope as `%if`).
    Ip(SocketAddr),
    /// A host name; the caller resolves it locally (no DNS beyond the system resolver is
    /// implied) and adds each result with [`AddressCache::add_manual`].
    Host {
        /// The name.
        host: String,
        /// The port.
        port: u16,
    },
}

/// A manual address that does not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected host:port with a port from 1 to 65535")]
pub struct ManualAddressError;

impl ManualAddress {
    /// Parse `ip:port`, `[ipv6]:port` or `name:port`.
    pub fn parse(s: &str) -> Result<Self, ManualAddressError> {
        let s = s.trim();
        if let Ok(a) = s.parse::<SocketAddr>() {
            return if a.port() == 0 {
                Err(ManualAddressError)
            } else {
                Ok(Self::Ip(a))
            };
        }
        let (host, port) = s.rsplit_once(':').ok_or(ManualAddressError)?;
        let port: u16 = port.parse().map_err(|_| ManualAddressError)?;
        let valid_host = !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_');
        if port == 0 || !valid_host {
            return Err(ManualAddressError);
        }
        Ok(Self::Host {
            host: host.to_owned(),
            port,
        })
    }
}

/// The persisted form (JSON-friendly: no map keys). Restore with [`AddressCache::from_snapshot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSnapshot {
    /// Format version (1).
    pub version: u32,
    /// Per-peer lists, peers as device ID strings.
    pub peers: Vec<(String, Vec<CachedAddress>)>,
    /// Manual addresses not bound to a peer.
    pub unbound: Vec<CachedAddress>,
}

/// The cache.
#[derive(Debug, Default)]
pub struct AddressCache {
    peers: HashMap<DeviceId, Vec<CachedAddress>>,
    unbound: Vec<CachedAddress>,
    on_link: Vec<IpPrefix>,
    extra_local: Vec<IpPrefix>,
    last_reset: HashMap<DeviceId, u64>,
}

impl AddressCache {
    /// An empty cache with the built-in local scope only.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the on-link prefixes (from the OS, changes with the network) and the user's extra
    /// local-scope prefixes. Entries outside scope stay stored but are not returned.
    pub fn set_scope(&mut self, on_link: Vec<IpPrefix>, extra_local: Vec<IpPrefix>) {
        self.on_link = on_link;
        self.extra_local = extra_local;
    }

    fn in_scope(&self, a: &SocketAddr) -> bool {
        is_local_scope(a.ip(), &self.on_link, &self.extra_local)
    }

    /// Validate an address for a source. Loopback is accepted only for manual entries
    /// (development on one host); discovered, learned and pairing loopback addresses are dropped.
    fn accept(&self, a: SocketAddr, source: AddrSource) -> Result<SocketAddr, CacheError> {
        let a = canonical(a);
        if a.port() == 0 {
            return Err(CacheError::InvalidPort);
        }
        if !self.in_scope(&a) || (a.ip().is_loopback() && source != AddrSource::Manual) {
            return Err(CacheError::NotLocalScope);
        }
        Ok(a)
    }

    fn known(&self, peer: &DeviceId, a: &SocketAddr) -> bool {
        self.peers
            .get(peer)
            .into_iter()
            .flatten()
            .chain(&self.unbound)
            .any(|e| e.addr == *a)
    }

    /// Addresses from mDNS/NSD for `peer`. Add-only: existing entries are never replaced, and a
    /// full list of good entries rejects new ones. See [`AddOutcome`] for the backoff signal.
    pub fn add_discovered(&mut self, peer: DeviceId, addrs: &[SocketAddr], now: u64) -> AddOutcome {
        let mut added = 0;
        for a in addrs {
            let Ok(a) = self.accept(*a, AddrSource::Discovered) else {
                continue;
            };
            if self.known(&peer, &a) {
                continue;
            }
            let list = self.peers.entry(peer).or_default();
            if insert(list, entry(a, AddrSource::Discovered, now)) {
                added += 1;
            }
        }
        let due = self
            .last_reset
            .get(&peer)
            .is_none_or(|t| now.saturating_sub(*t) >= BACKOFF_RESET_INTERVAL_SECS);
        let backoff_reset = added > 0 && due;
        if backoff_reset {
            self.last_reset.insert(peer, now);
        }
        AddOutcome {
            added,
            backoff_reset,
        }
    }

    /// Addresses from the pairing URI or the pairing connection's source. No backoff signal.
    /// Returns how many were added.
    pub fn add_pairing(&mut self, peer: DeviceId, addrs: &[SocketAddr], now: u64) -> usize {
        let mut added = 0;
        for a in addrs {
            let Ok(a) = self.accept(*a, AddrSource::Pairing) else {
                continue;
            };
            if self.known(&peer, &a) {
                continue;
            }
            let list = self.peers.entry(peer).or_default();
            if insert(list, entry(a, AddrSource::Pairing, now)) {
                added += 1;
            }
        }
        added
    }

    /// A user-entered address, bound to `peer` or unbound (tried for any peer).
    pub fn add_manual(
        &mut self,
        peer: Option<DeviceId>,
        addr: SocketAddr,
        now: u64,
    ) -> Result<(), CacheError> {
        let a = self.accept(addr, AddrSource::Manual)?;
        let list = match peer {
            Some(p) => self.peers.entry(p).or_default(),
            None => &mut self.unbound,
        };
        if let Some(e) = list.iter_mut().find(|e| e.addr == a) {
            e.source = AddrSource::Manual; // the user's entry now protects it from eviction
            return Ok(());
        }
        if insert(list, entry(a, AddrSource::Manual, now)) {
            Ok(())
        } else {
            Err(CacheError::Full)
        }
    }

    /// Remove a manual address (bound to `peer`, or unbound with `None`).
    pub fn remove_manual(&mut self, peer: Option<DeviceId>, addr: SocketAddr) {
        let a = canonical(addr);
        let list = match peer {
            Some(p) => self.peers.get_mut(&p),
            None => Some(&mut self.unbound),
        };
        if let Some(list) = list {
            list.retain(|e| !(e.addr == a && e.source == AddrSource::Manual));
        }
    }

    /// A session with `peer` worked through `addr` (the address the dialer used, or the
    /// listener's remote address, 06 §6.4). Adds the address if it is new (source-address
    /// learning); an address that is not local scope is ignored.
    pub fn record_success(&mut self, peer: DeviceId, addr: SocketAddr, now: u64) {
        let Ok(a) = self.accept(addr, AddrSource::Learned) else {
            // A manual loopback address that worked is still recorded below.
            if let Some(e) = self.find_mut(&peer, &canonical(addr)) {
                e.last_success = Some(now);
            }
            return;
        };
        if let Some(e) = self.find_mut(&peer, &a) {
            e.last_success = Some(now);
            return;
        }
        let list = self.peers.entry(peer).or_default();
        let mut e = entry(a, AddrSource::Learned, now);
        e.last_success = Some(now);
        insert(list, e);
    }

    /// A dial through `addr` failed.
    pub fn record_failure(&mut self, peer: DeviceId, addr: SocketAddr, now: u64) {
        if let Some(e) = self.find_mut(&peer, &canonical(addr)) {
            e.last_failure = Some(now);
        }
    }

    fn find_mut(&mut self, peer: &DeviceId, a: &SocketAddr) -> Option<&mut CachedAddress> {
        // Prefer the peer's own entry; an unbound manual address that worked is promoted by
        // `record_success` adding a learned entry for the peer instead.
        if self
            .peers
            .get(peer)
            .is_some_and(|l| l.iter().any(|e| e.addr == *a))
        {
            return self.peers.get_mut(peer)?.iter_mut().find(|e| e.addr == *a);
        }
        None
    }

    /// Where to try `peer`, most recently successful first, then the peer's other addresses,
    /// then unbound manual ones. Local scope only; at most 8 bound + 8 unbound.
    pub fn candidates(&self, peer: &DeviceId) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        let bound = self.peers.get(peer).map(Vec::as_slice).unwrap_or_default();
        for list in [bound, self.unbound.as_slice()] {
            let mut sorted: Vec<&CachedAddress> = list
                .iter()
                .filter(|e| {
                    self.in_scope(&e.addr)
                        && (!e.addr.ip().is_loopback() || e.source == AddrSource::Manual)
                })
                .collect();
            sorted.sort_by_key(|e| e.order_key());
            for e in sorted {
                if !out.contains(&e.addr) {
                    out.push(e.addr);
                }
            }
        }
        out
    }

    /// Forget a peer (unpaired).
    pub fn forget_peer(&mut self, peer: &DeviceId) {
        self.peers.remove(peer);
        self.last_reset.remove(peer);
    }

    /// Export for persistence.
    pub fn snapshot(&self) -> CacheSnapshot {
        let mut peers: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, l)| !l.is_empty())
            .map(|(p, l)| (p.to_string(), l.clone()))
            .collect();
        peers.sort_by(|a, b| a.0.cmp(&b.0));
        CacheSnapshot {
            version: 1,
            peers,
            unbound: self.unbound.clone(),
        }
    }

    /// Restore from a snapshot (untrusted storage): unknown versions give an empty cache;
    /// malformed peer IDs, out-of-scope addresses and overlong lists are dropped; non-manual
    /// loopback entries are dropped.
    pub fn from_snapshot(
        snap: CacheSnapshot,
        on_link: Vec<IpPrefix>,
        extra_local: Vec<IpPrefix>,
    ) -> Self {
        let mut c = Self::new();
        c.set_scope(on_link, extra_local);
        if snap.version != 1 {
            return c;
        }
        let sane =
            |c: &Self, e: &CachedAddress| c.accept(e.addr, e.source).is_ok_and(|a| a == e.addr);
        // The first entry of an address wins: duplicates would use up the bound.
        let distinct = |list: Vec<CachedAddress>| {
            let mut out: Vec<CachedAddress> = Vec::new();
            for e in list {
                if out.len() < MAX_CANDIDATES_PER_PEER && !out.iter().any(|x| x.addr == e.addr) {
                    out.push(e);
                }
            }
            out
        };
        for (p, list) in snap.peers {
            let Ok(peer) = p.parse::<DeviceId>() else {
                continue;
            };
            let list = distinct(list.into_iter().filter(|e| sane(&c, e)).collect());
            if !list.is_empty() {
                c.peers.insert(peer, list);
            }
        }
        c.unbound = distinct(
            snap.unbound
                .into_iter()
                .filter(|e| e.source == AddrSource::Manual && sane(&c, e))
                .collect(),
        );
        c
    }
}

fn entry(addr: SocketAddr, source: AddrSource, now: u64) -> CachedAddress {
    CachedAddress {
        addr,
        source,
        added: now,
        last_success: None,
        last_failure: None,
    }
}

/// Insert `e` (not yet present) into a bounded list; `false` if it was rejected.
///
/// When full, the victim is the worst *unproven non-manual* entry (discovered before pairing
/// before learned, failing before not failing, oldest first). Only a manual entry or a proven
/// (learned) one may then evict the least recently successful non-manual entry; a discovered or
/// pairing address never displaces a good one (SR1-13).
fn insert(list: &mut Vec<CachedAddress>, e: CachedAddress) -> bool {
    if list.len() < MAX_CANDIDATES_PER_PEER {
        list.push(e);
        return true;
    }
    let unproven = list
        .iter()
        .enumerate()
        .filter(|(_, x)| x.last_success.is_none() && x.source != AddrSource::Manual)
        .min_by_key(|(_, x)| (x.source.evict_rank(), !x.failed_since_success(), x.added))
        .map(|(i, _)| i);
    let victim = unproven.or_else(|| {
        if matches!(e.source, AddrSource::Manual | AddrSource::Learned) {
            list.iter()
                .enumerate()
                .filter(|(_, x)| x.source != AddrSource::Manual)
                .min_by_key(|(_, x)| (x.last_success, x.added))
                .map(|(i, _)| i)
        } else {
            None
        }
    });
    match victim {
        Some(i) => {
            list[i] = e;
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_crypto::Identity;

    fn peer() -> DeviceId {
        Identity::generate().device_id()
    }
    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    fn lan(i: u8) -> SocketAddr {
        sa(&format!("192.168.1.{i}:4000"))
    }

    #[test]
    fn local_scope_only_and_bound() {
        let mut c = AddressCache::new();
        let p = peer();
        let out = c.add_discovered(
            p,
            &[
                sa("8.8.8.8:1"),
                sa("127.0.0.1:4000"),
                sa("192.168.1.1:0"),
                lan(1),
                sa("[::ffff:10.1.1.1]:7"),
            ],
            100,
        );
        assert_eq!(out.added, 2);
        assert_eq!(c.candidates(&p), vec![sa("10.1.1.1:7"), lan(1)]);
        assert_eq!(
            c.add_manual(Some(p), sa("8.8.8.8:1"), 1),
            Err(CacheError::NotLocalScope)
        );
        assert_eq!(
            c.add_manual(Some(p), sa("10.0.0.1:0"), 1),
            Err(CacheError::InvalidPort)
        );
        // Bound of 8, newest discovered replaces the oldest unproven discovered.
        let addrs: Vec<_> = (1..=20).map(lan).collect();
        for (i, a) in addrs.iter().enumerate() {
            c.add_discovered(p, &[*a], 200 + i as u64);
        }
        let got = c.candidates(&p);
        assert_eq!(got.len(), MAX_CANDIDATES_PER_PEER);
        assert!(got.contains(&lan(20)) && !got.contains(&lan(2)));
    }

    #[test]
    fn extra_and_on_link_prefixes_and_scope_change() {
        let mut c = AddressCache::new();
        let p = peer();
        let ts = sa("100.100.1.1:5");
        assert_eq!(c.add_discovered(p, &[ts], 1).added, 0);
        c.set_scope(vec![], vec!["100.64.0.0/10".parse().unwrap()]);
        assert_eq!(c.add_discovered(p, &[ts], 1).added, 1);
        assert_eq!(c.candidates(&p), vec![ts]);
        // The prefix goes away: the entry stays stored but is not offered.
        c.set_scope(vec![], vec![]);
        assert!(c.candidates(&p).is_empty());
    }

    #[test]
    fn mru_ordering_and_failures() {
        let mut c = AddressCache::new();
        let p = peer();
        c.add_discovered(p, &[lan(1), lan(2), lan(3)], 10);
        c.record_success(p, lan(2), 20);
        c.record_success(p, lan(3), 30);
        assert_eq!(c.candidates(&p), vec![lan(3), lan(2), lan(1)]);
        c.record_success(p, lan(2), 40);
        assert_eq!(c.candidates(&p), vec![lan(2), lan(3), lan(1)]);
        c.add_discovered(p, &[lan(4)], 50);
        c.record_failure(p, lan(1), 60);
        // Never-succeeded: a failing one sorts after a fresh one.
        assert_eq!(c.candidates(&p), vec![lan(2), lan(3), lan(4), lan(1)]);
        // Source address learning adds an unknown address as the most recent success.
        c.record_success(p, sa("192.168.1.77:9"), 70);
        assert_eq!(c.candidates(&p)[0], sa("192.168.1.77:9"));
        // Out-of-scope success is ignored.
        c.record_success(p, sa("8.8.8.8:9"), 80);
        assert!(!c.candidates(&p).contains(&sa("8.8.8.8:9")));
    }

    #[test]
    fn discovery_never_replaces_good_entries() {
        let mut c = AddressCache::new();
        let p = peer();
        for i in 1..=8 {
            c.record_success(p, lan(i), 100 + u64::from(i));
        }
        let before = c.candidates(&p);
        assert_eq!(before.len(), 8);
        let out = c.add_discovered(p, &[lan(50), lan(51)], 500);
        assert_eq!(out.added, 0);
        assert!(!out.backoff_reset, "nothing new was added");
        assert_eq!(c.candidates(&p), before);
        assert_eq!(c.add_pairing(p, &[lan(52)], 501), 0);
        // A re-announcement of a known address changes nothing, including its rank.
        c.add_discovered(p, &[lan(1)], 600);
        assert_eq!(c.candidates(&p), before);
        // But a proven address may replace the least recently successful one.
        c.record_success(p, lan(60), 700);
        let after = c.candidates(&p);
        assert_eq!(after[0], lan(60));
        assert!(!after.contains(&lan(1)));
        assert_eq!(after.len(), 8);
    }

    #[test]
    fn spoofed_flood_cannot_evict_manual_or_proven() {
        let mut c = AddressCache::new();
        let p = peer();
        c.add_manual(Some(p), lan(100), 1).unwrap();
        c.record_success(p, lan(101), 2);
        for i in 1..=60 {
            c.add_discovered(p, &[lan(i)], 1000 + u64::from(i));
        }
        let got = c.candidates(&p);
        assert!(got.contains(&lan(100)) && got.contains(&lan(101)));
        assert_eq!(got.len(), 8);
    }

    #[test]
    fn backoff_reset_signal_is_rate_limited_per_peer() {
        let mut c = AddressCache::new();
        let (p, q) = (peer(), peer());
        let o = c.add_discovered(p, &[lan(1)], 1000);
        assert_eq!(
            o,
            AddOutcome {
                added: 1,
                backoff_reset: true
            }
        );
        // New address within 60 s: added, but no reset.
        let o = c.add_discovered(p, &[lan(2)], 1030);
        assert_eq!(
            o,
            AddOutcome {
                added: 1,
                backoff_reset: false
            }
        );
        // Known address: nothing.
        assert_eq!(
            c.add_discovered(p, &[lan(1)], 1100),
            AddOutcome {
                added: 0,
                backoff_reset: false
            }
        );
        // A different peer is independent.
        assert!(c.add_discovered(q, &[lan(1)], 1031).backoff_reset);
        // 60 s after the last signal (1000): allowed again.
        assert!(c.add_discovered(p, &[lan(3)], 1060).backoff_reset);
        assert!(!c.add_discovered(p, &[lan(4)], 1119).backoff_reset);
        assert!(c.add_discovered(p, &[lan(5)], 1120).backoff_reset);
        // Pairing and manual additions never signal.
        assert_eq!(c.add_pairing(p, &[lan(6)], 5000), 1);
    }

    #[test]
    fn manual_addresses() {
        let mut c = AddressCache::new();
        let p = peer();
        c.add_manual(None, sa("192.168.5.5:4001"), 1).unwrap();
        c.add_manual(Some(p), lan(9), 1).unwrap();
        assert_eq!(c.candidates(&p), vec![lan(9), sa("192.168.5.5:4001")]);
        assert_eq!(c.candidates(&peer()), vec![sa("192.168.5.5:4001")]);
        // Loopback is allowed for manual entries only.
        c.add_manual(None, sa("127.0.0.1:4002"), 1).unwrap();
        assert!(c.candidates(&peer()).contains(&sa("127.0.0.1:4002")));
        assert_eq!(c.add_discovered(p, &[sa("127.0.0.1:4002")], 2).added, 0);
        c.remove_manual(None, sa("192.168.5.5:4001"));
        assert_eq!(c.candidates(&peer()), vec![sa("127.0.0.1:4002")]);
        // Eight manual addresses (one above) fill the list; a ninth is refused.
        for i in 1..=7 {
            c.add_manual(Some(p), lan(100 + i), 1).unwrap();
        }
        assert_eq!(c.add_manual(Some(p), lan(200), 1), Err(CacheError::Full));
        // An unproven discovered address is evicted by a manual one.
        let q = peer();
        c.add_discovered(q, &(1..=8).map(lan).collect::<Vec<_>>(), 1);
        c.add_manual(Some(q), lan(99), 2).unwrap();
        assert!(c.candidates(&q).contains(&lan(99)));
        // Success through an unbound manual address learns it for the peer.
        c.record_success(q, sa("192.168.5.99:1"), 9);
        assert_eq!(c.candidates(&q)[0], sa("192.168.5.99:1"));
        c.forget_peer(&q);
        assert!(c.candidates(&q).iter().all(|a| *a != lan(99)));
    }

    #[test]
    fn manual_address_parsing() {
        assert_eq!(
            ManualAddress::parse("192.168.1.2:4000"),
            Ok(ManualAddress::Ip(sa("192.168.1.2:4000")))
        );
        assert_eq!(
            ManualAddress::parse(" [fd00::1]:4000 "),
            Ok(ManualAddress::Ip(sa("[fd00::1]:4000")))
        );
        assert_eq!(
            ManualAddress::parse("laptop.local:4000"),
            Ok(ManualAddress::Host {
                host: "laptop.local".into(),
                port: 4000
            })
        );
        for bad in [
            "",
            "192.168.1.2",
            "192.168.1.2:0",
            "host:0",
            "host:99999",
            ":4000",
            "a b:4",
            "ho/st:4",
            "[fd00::1]",
        ] {
            assert!(ManualAddress::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_round_trip_and_sanitising() {
        let mut c = AddressCache::new();
        let p = peer();
        c.add_discovered(p, &[lan(1), sa("[fe80::1%3]:9")], 10);
        c.record_success(p, lan(2), 20);
        c.add_manual(None, sa("192.168.7.7:7"), 5).unwrap();
        let json = serde_json::to_string(&c.snapshot()).unwrap();
        let snap: CacheSnapshot = serde_json::from_str(&json).unwrap();
        let r = AddressCache::from_snapshot(snap.clone(), vec![], vec![]);
        assert_eq!(r.candidates(&p), c.candidates(&p));
        assert_eq!(r.snapshot(), c.snapshot());
        // Tampered storage: out-of-scope and overlong lists are cut, unknown versions ignored.
        let mut bad = snap.clone();
        bad.peers[0].1.push(CachedAddress {
            addr: sa("8.8.8.8:1"),
            source: AddrSource::Learned,
            added: 0,
            last_success: Some(1),
            last_failure: None,
        });
        bad.peers.push(("not a device id".into(), vec![]));
        let r = AddressCache::from_snapshot(bad, vec![], vec![]);
        assert!(!r.candidates(&p).contains(&sa("8.8.8.8:1")));
        let mut v2 = snap;
        v2.version = 2;
        assert!(
            AddressCache::from_snapshot(v2, vec![], vec![])
                .candidates(&p)
                .is_empty()
        );
    }

    /// Found by the `cache_snapshot` fuzz target: duplicate entries in stored lists used up the
    /// per-peer bound and were exported again.
    #[test]
    fn snapshot_drops_duplicate_addresses() {
        let p = peer();
        let e = |a: SocketAddr| CachedAddress {
            addr: a,
            source: AddrSource::Manual,
            added: 1,
            last_success: None,
            last_failure: None,
        };
        // Eight copies of one address, then eight distinct ones: all eight distinct survive.
        let mut list = vec![e(lan(1)); 8];
        list.extend((2..=9).map(|i| e(lan(i))));
        let snap = CacheSnapshot {
            version: 1,
            peers: vec![(p.to_string(), list.clone())],
            unbound: list,
        };
        let c = AddressCache::from_snapshot(snap, vec![], vec![]);
        let out = c.snapshot();
        let expected: Vec<_> = (1..=8).map(lan).collect();
        let addrs = |l: &[CachedAddress]| l.iter().map(|e| e.addr).collect::<Vec<_>>();
        assert_eq!(addrs(&out.peers[0].1), expected);
        assert_eq!(addrs(&out.unbound), expected);
    }
}

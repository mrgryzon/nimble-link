// SPDX-License-Identifier: GPL-3.0-or-later
//! Pre-authentication admission control (docs/protocol/07 §7.1 "Pre-auth", §7.3), as a pure,
//! deterministic state machine. The endpoint asks it about every new inbound connection
//! attempt (`quinn::Incoming`) before any state is allocated and before anything is sent.
//!
//! Order of checks:
//! 1. source not local scope → drop silently (03 §3.1);
//! 2. per-source token bucket empty (burst 8, 1/s) → drop;
//! 3. ≥ 2 handshakes in flight from this source → drop;
//! 4. ≥ `max_inflight` (4, Android 2) inbound handshakes in flight → drop;
//! 5. ≥ 2 inbound handshakes in flight and the address is not validated → QUIC Retry;
//! 6. otherwise accept, holding one in-flight slot until the handshake ends.
//!
//! TCP connections (03 §3.9) share these budgets, see [`PreAuth::admit_tcp`].
//!
//! A source is an IPv4 address or an IPv6 `/64` (IPv4-mapped IPv6 counts as IPv4). The inbound
//! budget is separate from session slots and from this device's own dials (07 §7.3).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use crate::rate::TokenBucket;

/// Limits for inbound handshakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreAuthLimits {
    /// Inbound handshakes in flight in total (07 §7.1: 4, or 2 on Android).
    pub max_inflight: usize,
    /// Inbound handshakes in flight per source.
    pub max_inflight_per_source: usize,
    /// From this many handshakes in flight on, unvalidated sources get a Retry first.
    pub retry_threshold: usize,
    /// Per-source token bucket burst.
    pub source_burst: u32,
    /// Per-source token bucket refill, tokens per second.
    pub source_per_sec: u32,
    /// Most sources tracked at once; a new source beyond it is dropped (memory bound).
    pub max_sources: usize,
}

impl Default for PreAuthLimits {
    fn default() -> Self {
        Self {
            max_inflight: 4,
            max_inflight_per_source: 2,
            retry_threshold: 2,
            source_burst: 8,
            source_per_sec: 1,
            max_sources: 1024,
        }
    }
}

impl PreAuthLimits {
    /// The Android values (07 §7.1: ≤ 2 inbound handshakes in flight).
    pub fn android() -> Self {
        Self {
            max_inflight: 2,
            ..Self::default()
        }
    }
}

/// The per-source key: an IPv4 address or an IPv6 `/64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKey {
    /// IPv4 source (also IPv4-mapped IPv6).
    V4(Ipv4Addr),
    /// The upper 64 bits of an IPv6 source.
    V6(u64),
}

impl SourceKey {
    /// The key of `ip`.
    pub fn of(ip: IpAddr) -> Self {
        match ip.to_canonical() {
            IpAddr::V4(a) => SourceKey::V4(a),
            IpAddr::V6(a) => SourceKey::V6((u128::from(a) >> 64) as u64),
        }
    }
}

/// Why an attempt was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Source not local scope.
    NotLocal,
    /// Per-source rate exceeded.
    SourceRate,
    /// Too many handshakes in flight from this source.
    SourceInflight,
    /// Too many inbound handshakes in flight.
    Inflight,
    /// Too many sources tracked.
    TooManySources,
}

/// The decision for one inbound attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Accept; call [`PreAuth::release`] with the key when the handshake ends (in any way).
    Accept(SourceKey),
    /// Answer with a QUIC Retry (no state kept).
    Retry,
    /// Drop without any response.
    Drop(DropReason),
}

#[derive(Debug, Clone)]
struct Source {
    inflight: usize,
    /// One of `inflight` is a TCP connection.
    tcp: bool,
    bucket: TokenBucket,
}

/// Inbound admission state.
#[derive(Debug, Clone)]
pub struct PreAuth {
    limits: PreAuthLimits,
    inflight: usize,
    /// Those of `inflight` that are TCP connections.
    tcp_inflight: usize,
    sources: HashMap<SourceKey, Source>,
}

impl PreAuth {
    /// Empty state.
    pub fn new(limits: PreAuthLimits) -> Self {
        Self {
            limits,
            inflight: 0,
            tcp_inflight: 0,
            sources: HashMap::new(),
        }
    }

    /// Inbound handshakes in flight.
    pub fn inflight(&self) -> usize {
        self.inflight
    }

    /// Decide about an attempt from `ip`. `local_scope` is the 03 §3.1 predicate for `ip`;
    /// `validated` whether the address was validated by a Retry token; `may_retry` whether a
    /// Retry can be sent (it cannot for an already retried attempt).
    pub fn admit(
        &mut self,
        ip: IpAddr,
        local_scope: bool,
        validated: bool,
        may_retry: bool,
        now_ms: u64,
    ) -> Admission {
        if !local_scope {
            return Admission::Drop(DropReason::NotLocal);
        }
        let key = SourceKey::of(ip);
        let (limits, inflight) = (self.limits, self.inflight);
        let src = match self.take_token(key, now_ms) {
            Ok(src) => src,
            Err(reason) => return Admission::Drop(reason),
        };
        if src.inflight >= limits.max_inflight_per_source {
            return Admission::Drop(DropReason::SourceInflight);
        }
        if inflight >= limits.max_inflight {
            return Admission::Drop(DropReason::Inflight);
        }
        if inflight >= limits.retry_threshold && !validated {
            return if may_retry {
                Admission::Retry
            } else {
                Admission::Drop(DropReason::Inflight)
            };
        }
        src.inflight += 1;
        self.inflight += 1;
        Admission::Accept(key)
    }

    fn take_token(&mut self, key: SourceKey, now_ms: u64) -> Result<&mut Source, DropReason> {
        if !self.sources.contains_key(&key) && self.sources.len() >= self.limits.max_sources {
            self.gc(now_ms);
            if self.sources.len() >= self.limits.max_sources {
                return Err(DropReason::TooManySources);
            }
        }
        let limits = self.limits;
        let src = self.sources.entry(key).or_insert_with(|| Source {
            inflight: 0,
            tcp: false,
            bucket: TokenBucket::new(limits.source_burst, limits.source_per_sec, now_ms),
        });
        if src.bucket.try_take(now_ms) {
            Ok(src)
        } else {
            Err(DropReason::SourceRate)
        }
    }

    /// Decide about an accepted TCP connection from `ip`: [`Admission::Accept`] (then call
    /// [`PreAuth::release_tcp`] when it is authenticated or ends) or [`Admission::Drop`].
    ///
    /// It uses the same token bucket and places as UDP, so an attacker does not get two budgets.
    /// Two differences:
    /// - At most half of the places (at least one) go to TCP, and one per source: silent TCP
    ///   connections cannot keep UDP out, nor those of one source the TCP connections of others.
    /// - If the source or everything is full, `evict` may give up a UDP handshake of the same source
    ///   (it returns whether it did), and its place goes to the TCP connection. Where a firewall lets
    ///   UDP in but not out, a peer's UDP attempts hold its places until the deadline, and it would
    ///   never get in over TCP.
    pub fn admit_tcp(
        &mut self,
        ip: IpAddr,
        local_scope: bool,
        now_ms: u64,
        evict: impl FnOnce(SourceKey) -> bool,
    ) -> Admission {
        if !local_scope {
            return Admission::Drop(DropReason::NotLocal);
        }
        let key = SourceKey::of(ip);
        let limits = self.limits;
        let (inflight, tcp_inflight) = (self.inflight, self.tcp_inflight);
        let src = match self.take_token(key, now_ms) {
            Ok(src) => src,
            Err(reason) => return Admission::Drop(reason),
        };
        if tcp_inflight >= (limits.max_inflight / 2).max(1) {
            return Admission::Drop(DropReason::Inflight);
        }
        if src.tcp {
            return Admission::Drop(DropReason::SourceInflight);
        }
        let source_full = src.inflight >= limits.max_inflight_per_source;
        if source_full || inflight >= limits.max_inflight {
            // Otherwise the place changes hands: the counts stay.
            if src.inflight == 0 || !evict(key) {
                return Admission::Drop(if source_full {
                    DropReason::SourceInflight
                } else {
                    DropReason::Inflight
                });
            }
            src.tcp = true;
        } else {
            src.inflight += 1;
            src.tcp = true;
            self.inflight += 1;
        }
        self.tcp_inflight += 1;
        Admission::Accept(key)
    }

    /// The TCP connection admitted under `key` is authenticated or ended.
    pub fn release_tcp(&mut self, key: SourceKey) {
        self.tcp_inflight = self.tcp_inflight.saturating_sub(1);
        if let Some(src) = self.sources.get_mut(&key) {
            src.tcp = false;
        }
        self.release(key);
    }

    /// The handshake admitted under `key` ended (completed, failed or timed out).
    pub fn release(&mut self, key: SourceKey) {
        if let Some(src) = self.sources.get_mut(&key)
            && src.inflight > 0
        {
            src.inflight -= 1;
            self.inflight = self.inflight.saturating_sub(1);
        }
    }

    /// Forget sources with nothing in flight and a full bucket (no behaviour change).
    pub fn gc(&mut self, now_ms: u64) {
        self.sources
            .retain(|_, s| s.inflight > 0 || !s.bucket.is_full(now_ms));
    }

    /// Sources tracked.
    pub fn sources(&self) -> usize {
        self.sources.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn non_local_dropped_first() {
        let mut p = PreAuth::new(PreAuthLimits::default());
        assert_eq!(
            p.admit(ip("8.8.8.8"), false, true, true, 0),
            Admission::Drop(DropReason::NotLocal)
        );
        assert_eq!(p.sources(), 0);
    }

    #[test]
    fn per_source_inflight_and_retry() {
        let mut p = PreAuth::new(PreAuthLimits::default());
        let a = ip("192.168.1.10");
        let k = SourceKey::of(a);
        assert_eq!(p.admit(a, true, false, true, 0), Admission::Accept(k));
        assert_eq!(p.admit(a, true, false, true, 0), Admission::Accept(k));
        // Third from the same source: dropped, even when validated.
        assert_eq!(
            p.admit(a, true, true, false, 0),
            Admission::Drop(DropReason::SourceInflight)
        );
        // Another source: 2 in flight, so unvalidated gets a Retry, validated is accepted.
        let b = ip("192.168.1.11");
        assert_eq!(p.admit(b, true, false, true, 0), Admission::Retry);
        assert_eq!(
            p.admit(b, true, true, false, 0),
            Admission::Accept(SourceKey::of(b))
        );
        let c = ip("192.168.1.12");
        assert_eq!(
            p.admit(c, true, true, false, 0),
            Admission::Accept(SourceKey::of(c))
        );
        assert_eq!(p.inflight(), 4);
        let d = ip("192.168.1.13");
        assert_eq!(
            p.admit(d, true, true, false, 0),
            Admission::Drop(DropReason::Inflight)
        );
        p.release(k);
        p.release(k);
        p.release(k); // extra release is harmless
        assert_eq!(p.inflight(), 2);
        assert_eq!(
            p.admit(d, true, true, false, 0),
            Admission::Accept(SourceKey::of(d))
        );
    }

    #[test]
    fn tcp_shares_the_budget_and_leaves_places_for_udp() {
        let never = |_| false;
        let mut p = PreAuth::new(PreAuthLimits::default());
        assert_eq!(
            p.admit_tcp(ip("8.8.8.8"), false, 0, never),
            Admission::Drop(DropReason::NotLocal)
        );
        let a = ip("192.168.1.10");
        let k = SourceKey::of(a);
        assert_eq!(p.admit(a, true, false, true, 0), Admission::Accept(k));
        assert_eq!(p.admit_tcp(a, true, 0, never), Admission::Accept(k));
        // Two of the source, whatever they are.
        assert_eq!(
            p.admit(a, true, true, false, 0),
            Admission::Drop(DropReason::SourceInflight)
        );
        assert_eq!(
            p.admit_tcp(a, true, 0, never),
            Admission::Drop(DropReason::SourceInflight)
        );
        // One of them over TCP, even with a place left.
        p.release(k);
        assert_eq!(
            p.admit_tcp(a, true, 0, never),
            Admission::Drop(DropReason::SourceInflight)
        );
        assert_eq!(p.admit(a, true, true, false, 0), Admission::Accept(k));
        // Half of the four places are the most TCP gets; UDP still gets the last.
        let (b, c) = (ip("192.168.1.11"), ip("192.168.1.12"));
        assert!(matches!(
            p.admit_tcp(b, true, 0, never),
            Admission::Accept(_)
        ));
        assert_eq!(
            p.admit_tcp(c, true, 0, never),
            Admission::Drop(DropReason::Inflight)
        );
        assert!(matches!(
            p.admit(c, true, true, false, 0),
            Admission::Accept(_)
        ));
        assert_eq!(p.inflight(), 4);
        p.release_tcp(k);
        p.release(k);
        assert_eq!(p.inflight(), 2);
        // The tokens are shared too: `a` has used 6 of 8.
        for _ in 0..2 {
            let _ = p.admit_tcp(a, true, 0, never);
        }
        assert_eq!(
            p.admit(a, true, true, false, 0),
            Admission::Drop(DropReason::SourceRate)
        );
    }

    /// UDP gets in but not out: the attempts of a peer must not keep its TCP connection out.
    #[test]
    fn tcp_takes_the_place_of_the_same_sources_udp_handshake() {
        let mut p = PreAuth::new(PreAuthLimits::default());
        let a = ip("192.168.1.10");
        let k = SourceKey::of(a);
        for _ in 0..2 {
            assert_eq!(p.admit(a, true, false, true, 0), Admission::Accept(k));
        }
        let mut asked = None;
        let got = p.admit_tcp(a, true, 0, |key| {
            asked = Some(key);
            true
        });
        assert_eq!((got, asked), (Admission::Accept(k), Some(k)));
        assert_eq!(p.inflight(), 2);
        p.release_tcp(k);
        p.release(k);
        assert_eq!(p.inflight(), 0);

        // Full because of others: they are never asked to go.
        let mut p = PreAuth::new(PreAuthLimits::android());
        for i in 1..=2 {
            let ip = ip(&format!("192.168.1.{i}"));
            assert!(matches!(
                p.admit(ip, true, true, false, 0),
                Admission::Accept(_)
            ));
        }
        assert_eq!(
            p.admit_tcp(a, true, 0, |_| panic!("nothing of this source to evict")),
            Admission::Drop(DropReason::Inflight)
        );
    }

    /// Android (07 §7.3): of the two places TCP takes at most one, so one stays for UDP, and
    /// UDP handshakes do not keep TCP out while one is free.
    #[test]
    fn android_has_one_place_for_tcp_and_one_for_udp() {
        let mut p = PreAuth::new(PreAuthLimits::android());
        let none = |_| false;
        assert!(matches!(
            p.admit_tcp(ip("10.0.0.1"), true, 0, none),
            Admission::Accept(_)
        ));
        assert_eq!(
            p.admit_tcp(ip("10.0.0.2"), true, 0, none),
            Admission::Drop(DropReason::Inflight),
            "TCP cannot take the second place"
        );
        assert!(matches!(
            p.admit(ip("10.0.0.3"), true, false, true, 0),
            Admission::Accept(_)
        ));
        let mut p = PreAuth::new(PreAuthLimits::android());
        assert!(matches!(
            p.admit(ip("10.0.0.1"), true, false, true, 0),
            Admission::Accept(_)
        ));
        assert!(matches!(
            p.admit_tcp(ip("10.0.0.2"), true, 0, none),
            Admission::Accept(_)
        ));
    }

    #[test]
    fn android_budget_is_two() {
        let mut p = PreAuth::new(PreAuthLimits::android());
        assert!(matches!(
            p.admit(ip("10.0.0.1"), true, false, true, 0),
            Admission::Accept(_)
        ));
        assert!(matches!(
            p.admit(ip("10.0.0.2"), true, false, true, 0),
            Admission::Accept(_)
        ));
        assert_eq!(
            p.admit(ip("10.0.0.3"), true, true, false, 0),
            Admission::Drop(DropReason::Inflight)
        );
    }

    #[test]
    fn ipv6_keyed_by_slash_64() {
        let mut p = PreAuth::new(PreAuthLimits::default());
        let a = ip("fd00:1:2:3::1");
        let b = ip("fd00:1:2:3:ffff::2");
        assert_eq!(SourceKey::of(a), SourceKey::of(b));
        assert_ne!(SourceKey::of(a), SourceKey::of(ip("fd00:1:2:4::1")));
        assert_eq!(
            SourceKey::of(ip("::ffff:10.0.0.1")),
            SourceKey::of(ip("10.0.0.1"))
        );
        assert!(matches!(
            p.admit(a, true, true, false, 0),
            Admission::Accept(_)
        ));
        assert!(matches!(
            p.admit(b, true, true, false, 0),
            Admission::Accept(_)
        ));
        assert_eq!(
            p.admit(ip("fd00:1:2:3::99"), true, true, false, 0),
            Admission::Drop(DropReason::SourceInflight)
        );
    }

    #[test]
    fn source_bucket_burst_8_then_1_per_s() {
        let mut p = PreAuth::new(PreAuthLimits::default());
        let a = ip("10.1.1.1");
        let k = SourceKey::of(a);
        for _ in 0..8 {
            assert_eq!(p.admit(a, true, true, false, 0), Admission::Accept(k));
            p.release(k);
        }
        assert_eq!(
            p.admit(a, true, true, false, 500),
            Admission::Drop(DropReason::SourceRate)
        );
        assert_eq!(p.admit(a, true, true, false, 1000), Admission::Accept(k));
        p.release(k);
        p.gc(100_000);
        assert_eq!(p.sources(), 0);
    }

    #[test]
    fn source_table_is_bounded() {
        let mut p = PreAuth::new(PreAuthLimits {
            max_sources: 2,
            ..PreAuthLimits::default()
        });
        assert!(matches!(
            p.admit(ip("10.0.0.1"), true, true, false, 0),
            Admission::Accept(_)
        ));
        assert!(matches!(
            p.admit(ip("10.0.0.2"), true, true, false, 0),
            Admission::Accept(_)
        ));
        assert_eq!(
            p.admit(ip("10.0.0.3"), true, true, false, 0),
            Admission::Drop(DropReason::TooManySources)
        );
    }

    proptest! {
        /// Whatever the sequence, the counters never exceed the limits and releases balance.
        #[test]
        fn limits_hold(ops in proptest::collection::vec((0u8..6, any::<bool>(), any::<bool>(), 0u64..3000), 1..200)) {
            let limits = PreAuthLimits::default();
            let mut p = PreAuth::new(limits);
            let mut held: Vec<SourceKey> = Vec::new();
            let mut now = 0;
            for (src, validated, release, dt) in ops {
                now += dt;
                if release && !held.is_empty() {
                    let k = held.remove(0);
                    p.release(k);
                } else {
                    let a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, src));
                    if let Admission::Accept(k) = p.admit(a, true, validated, !validated, now) {
                        held.push(k);
                    }
                }
                prop_assert!(p.inflight() <= limits.max_inflight);
                prop_assert_eq!(p.inflight(), held.len());
                for k in &held {
                    prop_assert!(held.iter().filter(|x| *x == k).count() <= limits.max_inflight_per_source);
                }
            }
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of the dial rule: unit tests per rule, and a proptest simulation of two devices
//! (`lo`, `hi`) connected by a network with arbitrary delays and unreachable addresses.

use std::collections::{BTreeMap, BinaryHeap};
use std::net::SocketAddr;

use proptest::prelude::{
    ProptestConfig, Strategy, TestCaseError, any, prop_assert, prop_assert_eq, proptest,
};

use super::*;

fn addr(i: u16) -> SocketAddr {
    SocketAddr::from(([192, 168, 1, 10], 50_000 + i))
}

/// A fixed "random" source for unit tests: always returns `v` (clamped).
struct Fixed(u64);
impl Rng for Fixed {
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.0.min(n - 1) }
    }
}

struct T {
    link: PeerLink,
    ids: ConnIds,
    rng: Fixed,
    now: u64,
}

impl T {
    fn new(lo: bool) -> Self {
        Self {
            link: PeerLink::new(lo, DialTiming::default()),
            ids: ConnIds::default(),
            rng: Fixed(0),
            now: 0,
        }
    }
    fn ctx(&mut self) -> Ctx<'_> {
        Ctx {
            now_ms: self.now,
            rng: &mut self.rng,
            ids: &mut self.ids,
        }
    }
    fn at(&mut self, now: u64) -> &mut Self {
        self.now = now;
        self
    }
    fn addrs(&mut self, a: &[SocketAddr], disc: bool) -> Vec<Action> {
        let mut link = self.link.clone();
        let out = link.set_addresses(a, disc, &mut self.ctx());
        self.link = link;
        out
    }
    fn run<F: FnOnce(&mut PeerLink, &mut Ctx<'_>) -> Vec<Action>>(&mut self, f: F) -> Vec<Action> {
        let mut link = self.link.clone();
        let out = f(&mut link, &mut self.ctx());
        self.link = link;
        out
    }
}

fn dials(out: &[Action]) -> Vec<(ConnId, SocketAddr)> {
    out.iter()
        .filter_map(|a| match a {
            Action::Dial { conn, addr, .. } => Some((*conn, *addr)),
            _ => None,
        })
        .collect()
}

#[test]
fn lo_dials_at_once_with_stagger() {
    let mut t = T::new(true);
    let out = t.addrs(&[addr(1), addr(2), addr(3)], false);
    assert_eq!(dials(&out), vec![(1, addr(1))]);
    assert_eq!(t.link.next_wakeup(), Some(250));
    assert!(dials(&t.at(249).run(|l, c| l.tick(c))).is_empty());
    assert_eq!(dials(&t.at(250).run(|l, c| l.tick(c))), vec![(2, addr(2))]);
    // The second attempt completes first: it wins, the others are closed.
    let out = t.at(300).run(|l, c| l.attempt_connected(2, c));
    assert_eq!(
        out,
        vec![
            Action::CloseDuplicate { conn: 1 },
            Action::SendHello { conn: 2 }
        ]
    );
    // No third attempt after a winner.
    assert!(t.at(1000).run(|l, c| l.tick(c)).is_empty());
    let out = t.at(320).run(|l, c| l.hello_received(2, c));
    assert_eq!(out, vec![Action::SessionUp { conn: 2 }]);
    // The successful address is tried first next time.
    assert_eq!(t.link.candidates()[0], addr(2));
}

fn dials_via(out: &[Action]) -> Vec<(ConnId, SocketAddr, Via)> {
    out.iter()
        .filter_map(|a| match a {
            Action::Dial { conn, addr, via } => Some((*conn, *addr, *via)),
            _ => None,
        })
        .collect()
}

#[test]
fn tcp_starts_after_the_delay_with_the_same_stagger() {
    let mut t = T::new(true);
    let out = t.addrs(&[addr(1), addr(2)], false);
    assert_eq!(dials_via(&out), [(1, addr(1), Via::Udp)]);
    t.at(250).run(|l, c| l.tick(c));
    assert_eq!(t.link.next_wakeup(), Some(2_000));
    assert!(t.at(1_999).run(|l, c| l.tick(c)).is_empty());
    let out = t.at(2_000).run(|l, c| l.tick(c));
    assert_eq!(dials_via(&out), [(3, addr(1), Via::Tcp)]);
    let out = t.at(2_250).run(|l, c| l.tick(c));
    assert_eq!(dials_via(&out), [(4, addr(2), Via::Tcp)]);
    // A UDP attempt that completes late wins as any other.
    let out = t.at(2_300).run(|l, c| l.attempt_connected(2, c));
    assert_eq!(
        out,
        [
            Action::CloseDuplicate { conn: 1 },
            Action::CloseDuplicate { conn: 3 },
            Action::CloseDuplicate { conn: 4 },
            Action::SendHello { conn: 2 },
        ]
    );
}

#[test]
fn an_address_that_answered_over_udp_is_not_tried_over_tcp() {
    let mut t = T::new(true);
    t.addrs(&[addr(1), addr(2)], false);
    t.at(250).run(|l, c| l.tick(c));
    // Address 1 answers with another key, address 2 is silent.
    assert!(t.at(300).run(|l, c| l.attempt_failed(1, c)).is_empty());
    let out = t.at(2_000).run(|l, c| l.tick(c));
    assert_eq!(dials_via(&out), [(3, addr(2), Via::Tcp)]);
    // The round fails when both of its attempts have.
    t.at(2_100).run(|l, c| l.attempt_failed(3, c));
    assert!(t.link.dialing());
    t.at(10_250).run(|l, c| l.attempt_failed(2, c));
    assert!(!t.link.dialing());
    assert_eq!(t.link.failures(), 1);

    // All answered: the round fails at once, without waiting for TCP.
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.at(50).run(|l, c| l.attempt_failed(1, c));
    assert!(!t.link.dialing());

    // Too many dials at once: that is no answer.
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_not_started(1, c));
    let out = t.at(2_000).run(|l, c| l.tick(c));
    assert_eq!(dials_via(&out), [(2, addr(1), Via::Tcp)]);
}

#[test]
fn tcp_starts_sooner_after_a_tcp_session_until_the_network_changes() {
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.at(2_000).run(|l, c| l.tick(c));
    t.at(2_010).run(|l, c| l.attempt_connected(2, c));
    t.at(2_020).run(|l, c| l.hello_received(2, c));
    t.at(3_000).run(|l, c| l.closed(2, ConnEnd::Duplicate, c));
    // UDP is still first.
    assert!(t.link.dialing());
    assert_eq!(t.link.next_wakeup(), Some(3_500));
    let out = t.at(3_500).run(|l, c| l.tick(c));
    assert_eq!(dials_via(&out), [(4, addr(1), Via::Tcp)]);
    for conn in [3, 4] {
        t.run(|l, c| l.attempt_failed(conn, c));
    }
    t.at(4_000).run(|l, c| l.network_changed(c));
    assert_eq!(t.link.next_wakeup(), Some(6_000));

    // Also when the peer dialed.
    let mut t = T::new(true);
    let conn = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(conn, Via::Tcp, c));
    t.run(|l, c| l.hello_received(conn, c));
    t.addrs(&[addr(1)], false);
    t.at(100).run(|l, c| l.closed(conn, ConnEnd::Duplicate, c));
    assert_eq!(t.link.next_wakeup(), Some(600));
}

#[test]
fn hi_waits_for_grace_and_jitter() {
    let mut t = T::new(false);
    t.rng = Fixed(700);
    assert!(t.addrs(&[addr(1)], false).is_empty());
    assert_eq!(t.link.next_wakeup(), Some(3_700));
    assert!(t.at(3_699).run(|l, c| l.tick(c)).is_empty());
    assert_eq!(
        dials(&t.at(3_700).run(|l, c| l.tick(c))),
        vec![(1, addr(1))]
    );
}

#[test]
fn hi_does_not_dial_while_lo_handshake_in_progress() {
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    // An inbound connection from lo authenticated, Hello not yet received.
    let inbound = t.ids.next_id();
    t.at(100)
        .run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    assert!(dials(&t.at(3_000).run(|l, c| l.tick(c))).is_empty());
    // Re-armed; lo's Hello arrives: session, no dial.
    let out = t.at(3_100).run(|l, c| l.hello_received(inbound, c));
    assert_eq!(out, vec![Action::SessionUp { conn: inbound }]);
    assert!(t.at(10_000).run(|l, c| l.tick(c)).is_empty());
    assert_eq!(t.link.next_wakeup(), None);

    // Pre-auth handshake from a known address of lo also blocks.
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.set_inbound_handshake(true, c));
    assert!(dials(&t.at(3_000).run(|l, c| l.tick(c))).is_empty());
    t.run(|l, c| l.set_inbound_handshake(false, c));
    let wake = t.link.next_wakeup().unwrap();
    assert_eq!(wake, 6_000);
    assert_eq!(dials(&t.at(wake).run(|l, c| l.tick(c))).len(), 1);
}

/// SR2-04: a pre-auth inbound handshake that never ends (spoofed `Initial`s from `lo`'s
/// address) defers `hi` for at most one handshake deadline after the grace period.
#[test]
fn hi_deferral_for_preauth_handshakes_is_capped() {
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.set_inbound_handshake(true, c));
    // Grace (3 s with Fixed(0)) fires: deferred.
    assert!(dials(&t.at(3_000).run(|l, c| l.tick(c))).is_empty());
    let mut now = 3_000;
    let mut dialed_at = None;
    for _ in 0..20 {
        let Some(w) = t.link.next_wakeup().filter(|w| *w > now && *w <= 30_000) else {
            break;
        };
        now = w;
        // The flag flickers off and on between timer fires (a new spoofed Initial each time).
        t.at(now - 1).run(|l, c| l.set_inbound_handshake(false, c));
        t.at(now - 1).run(|l, c| l.set_inbound_handshake(true, c));
        if !dials(&t.at(now).run(|l, c| l.tick(c))).is_empty() {
            dialed_at = Some(now);
            break;
        }
    }
    assert_eq!(dialed_at, Some(3_000 + DEFAULT_INBOUND_DEFER_CAP_MS));

    // A configured cap (the transport's handshake deadline) is used instead.
    let mut t = T::new(false);
    t.link = PeerLink::new(false, DialTiming::default()).with_inbound_defer_cap(2_000);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.set_inbound_handshake(true, c));
    assert!(dials(&t.at(3_000).run(|l, c| l.tick(c))).is_empty());
    assert_eq!(t.link.next_wakeup(), Some(5_000));
    assert_eq!(dials(&t.at(5_000).run(|l, c| l.tick(c))).len(), 1);

    // An authenticated inbound connection from lo (bounded by the Hello timeout) still defers.
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    let inbound = t.ids.next_id();
    t.at(100)
        .run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    for now in [3_000, 6_000, 9_000, 12_000, 15_000] {
        assert!(dials(&t.at(now).run(|l, c| l.tick(c))).is_empty());
    }
}

#[test]
fn hi_does_not_dial_with_a_session() {
    let mut t = T::new(false);
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    t.run(|l, c| l.hello_received(inbound, c));
    assert!(t.addrs(&[addr(1)], false).is_empty());
    assert!(t.at(10_000).run(|l, c| l.tick(c)).is_empty());
}

#[test]
fn dedup_different_dialers_keeps_lo_dialed() {
    // As lo: our attempt becomes ready while hi's connection is established.
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    let out = t.at(10).run(|l, c| l.hello_received(inbound, c));
    assert_eq!(out, vec![Action::SessionUp { conn: inbound }]);
    let out = t.at(20).run(|l, c| l.attempt_connected(1, c));
    assert_eq!(
        out,
        vec![
            Action::SendHello { conn: 1 },
            Action::CloseDuplicate { conn: inbound },
            Action::SessionDown {
                conn: inbound,
                reason: DownReason::Replaced
            },
        ]
    );
    let out = t.at(30).run(|l, c| l.hello_received(1, c));
    assert_eq!(out, vec![Action::SessionUp { conn: 1 }]);

    // As hi: our own connection is established, lo's becomes ready: ours is closed.
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    t.at(4_000).run(|l, c| l.tick(c));
    t.at(4_010).run(|l, c| l.attempt_connected(1, c));
    let out = t.at(4_020).run(|l, c| l.hello_received(1, c));
    assert_eq!(out, vec![Action::SessionUp { conn: 1 }]);
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    let out = t.at(4_030).run(|l, c| l.hello_received(inbound, c));
    assert_eq!(
        out,
        vec![
            Action::CloseDuplicate { conn: 1 },
            Action::SessionDown {
                conn: 1,
                reason: DownReason::Replaced
            },
            Action::SessionUp { conn: inbound },
        ]
    );
}

#[test]
fn dedup_loser_is_the_new_one_when_hi_dialed() {
    // As lo: our own connection is ready; hi's becomes ready later and loses.
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_connected(1, c));
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    let out = t.run(|l, c| l.hello_received(inbound, c));
    // Not established yet: no probe.
    assert_eq!(out, vec![Action::CloseDuplicate { conn: inbound }]);
    assert_eq!(
        t.run(|l, c| l.hello_received(1, c)),
        vec![Action::SessionUp { conn: 1 }]
    );
}

/// `lo` with an established session it dialed, then a ready connection from `hi`.
fn lo_with_duplicate() -> (T, Vec<Action>, ConnId) {
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_connected(1, c));
    t.run(|l, c| l.hello_received(1, c));
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    let out = t.at(10).run(|l, c| l.hello_received(inbound, c));
    (t, out, inbound)
}

#[test]
fn lo_probes_the_session_that_beats_a_new_connection() {
    let (_, out, inbound) = lo_with_duplicate();
    assert_eq!(
        out,
        vec![
            Action::CloseDuplicate { conn: inbound },
            Action::Probe { conn: 1 }
        ]
    );
}

#[test]
fn dead_probed_session_is_redialed_without_backoff() {
    let (mut t, _, _) = lo_with_duplicate();
    t.link.probe_failed(1);
    let out = t.at(6_000).run(|l, c| l.closed(1, ConnEnd::Other, c));
    assert!(matches!(out[0], Action::SessionDown { conn: 1, .. }));
    assert_eq!(dials(&out).len(), 1, "{out:?}");

    // The same end without a failed probe waits for the backoff.
    let (mut t, _, _) = lo_with_duplicate();
    let out = t.at(6_000).run(|l, c| l.closed(1, ConnEnd::Other, c));
    assert!(dials(&out).is_empty(), "{out:?}");
}

#[test]
fn hi_never_probes() {
    // Its own session loses against lo's new connection; the same dialer replaces too.
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    t.at(4_000).run(|l, c| l.tick(c));
    t.run(|l, c| l.attempt_connected(1, c));
    t.run(|l, c| l.hello_received(1, c));
    for _ in 0..2 {
        let inbound = t.ids.next_id();
        t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
        let out = t.run(|l, c| l.hello_received(inbound, c));
        assert!(
            !out.iter().any(|a| matches!(a, Action::Probe { .. })),
            "{out:?}"
        );
    }
}

#[test]
fn dedup_same_dialer_keeps_later_ready() {
    // As hi (listener): lo's first connection is the session, then lo dials again.
    let mut t = T::new(false);
    let a = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(a, Via::Udp, c));
    t.run(|l, c| l.hello_received(a, c));
    let b = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(b, Via::Udp, c));
    let out = t.run(|l, c| l.hello_received(b, c));
    assert_eq!(
        out,
        vec![
            Action::CloseDuplicate { conn: a },
            Action::SessionDown {
                conn: a,
                reason: DownReason::Replaced
            },
            Action::SessionUp { conn: b },
        ]
    );
}

#[test]
fn listener_never_closes_non_ready() {
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_connected(1, c));
    t.run(|l, c| l.hello_received(1, c));
    // An inbound connection that never becomes ready is left alone (ends by HELLO_TIMEOUT).
    let x = t.ids.next_id();
    assert!(
        t.run(|l, c| l.inbound_authenticated(x, Via::Udp, c))
            .is_empty()
    );
    assert!(t.link.knows(x));
    assert!(t.run(|l, c| l.closed(x, ConnEnd::Other, c)).is_empty());
    assert_eq!(t.link.session(), Some(1));
}

#[test]
fn backoff_after_failed_rounds_and_sessions() {
    let mut t = T::new(true);
    t.rng = Fixed(20); // jitter factor 100 %
    t.addrs(&[addr(1)], false);
    assert!(t.at(10_000).run(|l, c| l.attempt_failed(1, c)).is_empty());
    assert_eq!(t.link.next_wakeup(), Some(11_000));
    assert_eq!(
        dials(&t.at(11_000).run(|l, c| l.tick(c))),
        vec![(2, addr(1))]
    );
    t.at(12_000).run(|l, c| l.attempt_failed(2, c));
    assert_eq!(t.link.next_wakeup(), Some(14_000));
    t.at(14_000).run(|l, c| l.tick(c));
    t.at(14_010).run(|l, c| l.attempt_connected(3, c));
    t.at(14_020).run(|l, c| l.hello_received(3, c));
    // A short session: the count keeps growing.
    let out = t.at(20_000).run(|l, c| l.closed(3, ConnEnd::Other, c));
    assert_eq!(
        out,
        vec![Action::SessionDown {
            conn: 3,
            reason: DownReason::Ended(ConnEnd::Other)
        }]
    );
    assert_eq!(t.link.next_wakeup(), Some(24_000));
    // Network change resets.
    let out = t.at(21_000).run(|l, c| l.network_changed(c));
    assert_eq!(dials(&out), vec![(4, addr(1))]);
    assert_eq!(t.link.failures(), 0);
}

#[test]
fn backoff_caps_at_five_minutes_with_jitter() {
    let timing = DialTiming::default();
    assert_eq!(timing.backoff_ms(0, &mut Fixed(20)), 1_000);
    assert_eq!(timing.backoff_ms(1, &mut Fixed(20)), 2_000);
    assert_eq!(timing.backoff_ms(30, &mut Fixed(20)), 300_000);
    assert_eq!(timing.backoff_ms(30, &mut Fixed(0)), 240_000);
    assert_eq!(timing.backoff_ms(30, &mut Fixed(40)), 360_000);
    assert_eq!(timing.backoff_ms(u32::MAX, &mut Fixed(20)), 300_000);
}

#[test]
fn stable_session_resets_failures() {
    let mut t = T::new(true);
    t.rng = Fixed(20);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_failed(1, c));
    t.at(1_000).run(|l, c| l.tick(c));
    t.run(|l, c| l.attempt_failed(2, c));
    assert_eq!(t.link.failures(), 2);
    t.at(3_000).run(|l, c| l.tick(c));
    t.run(|l, c| l.attempt_connected(3, c));
    t.run(|l, c| l.hello_received(3, c));
    t.at(70_000).run(|l, c| l.closed(3, ConnEnd::Other, c));
    assert_eq!(t.link.next_wakeup(), Some(71_000));
}

#[test]
fn duplicate_and_unpaired_ends() {
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.run(|l, c| l.attempt_connected(1, c));
    t.run(|l, c| l.hello_received(1, c));
    // Duplicate: no backoff, dial again at once.
    let out = t.at(5).run(|l, c| l.closed(1, ConnEnd::Duplicate, c));
    assert_eq!(dials(&out), vec![(2, addr(1))]);
    t.run(|l, c| l.attempt_connected(2, c));
    t.run(|l, c| l.hello_received(2, c));
    // Unpaired: never again.
    t.at(10).run(|l, c| l.closed(2, ConnEnd::Unpaired, c));
    assert!(t.at(1_000_000).run(|l, c| l.tick(c)).is_empty());
    assert_eq!(t.link.next_wakeup(), None);
}

fn fail_all(t: &mut T) {
    for id in t.link.conn_ids() {
        t.run(|l, c| l.attempt_failed(id, c));
    }
}

fn fire(t: &mut T) -> Vec<Action> {
    let w = t.link.next_wakeup().expect("wakeup");
    t.at(w).run(|l, c| l.tick(c))
}

#[test]
fn discovery_address_resets_backoff_once_per_minute() {
    let mut t = T::new(true);
    t.rng = Fixed(20);
    t.addrs(&[addr(1)], false);
    fail_all(&mut t);
    fire(&mut t);
    fail_all(&mut t);
    fire(&mut t);
    fail_all(&mut t);
    assert_eq!(t.link.failures(), 3);
    assert_eq!(t.link.next_wakeup(), Some(t.now + 4_000));
    // A new address from discovery: reset, dial now.
    let now = t.now + 1;
    let out = t.at(now).addrs(&[addr(1), addr(2)], true);
    assert_eq!(dials(&out), vec![(4, addr(1))]);
    assert_eq!(t.link.failures(), 0);
    fail_all(&mut t);
    fire(&mut t);
    fail_all(&mut t);
    assert_eq!(t.link.failures(), 1);
    // Another new address within 60 s: no reset.
    t.at(now + 30_000).addrs(&[addr(1), addr(2), addr(3)], true);
    assert_eq!(t.link.failures(), 1);
    // A new address from another source never resets.
    t.at(now + 70_000)
        .addrs(&[addr(1), addr(2), addr(3), addr(4)], false);
    assert_eq!(t.link.failures(), 1);
    // After 60 s, discovery may reset again.
    t.at(now + 70_001)
        .addrs(&[addr(1), addr(2), addr(3), addr(4), addr(5)], true);
    assert_eq!(t.link.failures(), 0);
}

#[test]
fn new_address_joins_running_round() {
    let mut t = T::new(true);
    t.addrs(&[addr(1)], false);
    t.at(10).addrs(&[addr(1), addr(2)], false);
    assert_eq!(dials(&t.at(250).run(|l, c| l.tick(c))), vec![(2, addr(2))]);
}

#[test]
fn hi_stops_its_round_when_lo_connection_is_ready() {
    let mut t = T::new(false);
    t.addrs(&[addr(1), addr(2)], false);
    t.at(4_000).run(|l, c| l.tick(c));
    assert!(t.link.dialing());
    let inbound = t.ids.next_id();
    t.run(|l, c| l.inbound_authenticated(inbound, Via::Udp, c));
    let out = t.at(4_100).run(|l, c| l.hello_received(inbound, c));
    assert_eq!(
        out,
        vec![
            Action::CloseDuplicate { conn: 1 },
            Action::SessionUp { conn: inbound }
        ]
    );
    // A late completion of our attempt is closed at once.
    assert!(t.at(4_300).run(|l, c| l.tick(c)).is_empty());
    assert_eq!(
        t.run(|l, c| l.attempt_connected(1, c)),
        Vec::<Action>::new(),
        "forgotten attempt"
    );
}

#[test]
fn skip_grace_once() {
    let mut t = T::new(false);
    t.addrs(&[addr(1)], false);
    assert_eq!(dials(&t.at(1).run(|l, c| l.skip_grace_once(c))).len(), 1);
}

// ---------------------------------------------------------------------------------------
// Simulation of two devices.

const LO: usize = 0;
const HI: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ev {
    Learn(usize),
    Tick(usize),
    DialerConnected(usize),
    DialFailed(usize),
    ListenerHandshake(usize),
    HelloAtListener(usize),
    HelloAtDialer(usize),
    CloseAt(usize, usize, bool),
    HelloTimeout(usize),
    NetworkChange(usize),
}

/// What an address of the peer answers to.
#[derive(Debug, Clone, Copy)]
struct Reach {
    udp: bool,
    tcp: bool,
}

const UDP_ONLY: Reach = Reach {
    udp: true,
    tcp: false,
};

#[derive(Debug, Clone)]
struct GConn {
    dialer: usize,
    via: Via,
    ids: [Option<ConnId>; 2],
    closed: [bool; 2],
    handshaked_at_listener: Option<u64>,
    listener_ready: bool,
}

struct Dev {
    link: PeerLink,
    ids: ConnIds,
    rng: SplitMix,
    session: Option<ConnId>,
    by_id: BTreeMap<ConnId, usize>,
    peer_addrs: Vec<SocketAddr>,
    reachable: Vec<Reach>,
    dialed_reachable: bool,
    round_start: u64,
    tcp_dials: u32,
}

struct Sim {
    now: u64,
    seq: u64,
    queue: BinaryHeap<std::cmp::Reverse<(u64, u64, Ev)>>,
    devs: [Dev; 2],
    conns: Vec<GConn>,
    net: SplitMix,
    max_lat: u64,
}

impl Sim {
    fn push(&mut self, at: u64, ev: Ev) {
        self.seq += 1;
        self.queue.push(std::cmp::Reverse((at, self.seq, ev)));
    }

    fn lat(&mut self) -> u64 {
        1 + self.net.below(self.max_lat)
    }

    fn step<F>(&mut self, d: usize, f: F)
    where
        F: FnOnce(&mut PeerLink, &mut Ctx<'_>) -> Vec<Action>,
    {
        let now = self.now;
        let dev = &mut self.devs[d];
        let dialing = dev.link.dialing();
        let actions = {
            let mut ctx = Ctx {
                now_ms: now,
                rng: &mut dev.rng,
                ids: &mut dev.ids,
            };
            f(&mut dev.link, &mut ctx)
        };
        if !dialing && dev.link.dialing() {
            dev.round_start = now;
        }
        for a in actions {
            self.execute(d, a);
        }
        if let Some(w) = self.devs[d].link.next_wakeup() {
            self.push(w.max(now), Ev::Tick(d));
        }
    }

    fn execute(&mut self, d: usize, a: Action) {
        let other = 1 - d;
        match a {
            Action::Dial { conn, addr, via } => {
                let idx = self.devs[d]
                    .peer_addrs
                    .iter()
                    .position(|x| *x == addr)
                    .expect("known addr");
                let reach = self.devs[d].reachable[idx];
                let reachable = match via {
                    Via::Udp => reach.udp,
                    Via::Tcp => reach.tcp,
                };
                if via == Via::Tcp {
                    let dev = &mut self.devs[d];
                    dev.tcp_dials += 1;
                    assert!(self.now >= dev.round_start + dev.link.timing.tcp_delay_again_ms);
                }
                let g = self.conns.len();
                let mut ids = [None, None];
                ids[d] = Some(conn);
                self.conns.push(GConn {
                    dialer: d,
                    via,
                    ids,
                    closed: [false, false],
                    handshaked_at_listener: None,
                    listener_ready: false,
                });
                self.devs[d].by_id.insert(conn, g);
                if reachable {
                    self.devs[d].dialed_reachable = true;
                    let hs = 2 * self.lat();
                    let extra = self.lat();
                    self.push(self.now + hs, Ev::DialerConnected(g));
                    self.push(self.now + hs + extra, Ev::ListenerHandshake(g));
                } else {
                    // Blocked UDP is silence until the deadline, never an answer.
                    let blocked = via == Via::Udp && reach.tcp;
                    let t = if blocked {
                        10_000
                    } else {
                        100 + self.net.below(2_000)
                    };
                    self.push(self.now + t, Ev::DialFailed(g));
                }
            }
            Action::SendHello { conn } => {
                let g = self.devs[d].by_id[&conn];
                let at = self.now + self.lat();
                self.push(at, Ev::HelloAtListener(g));
            }
            Action::CloseDuplicate { conn } => {
                let g = self.devs[d].by_id[&conn];
                self.conns[g].closed[d] = true;
                let at = self.now + self.lat();
                self.push(at, Ev::CloseAt(other, g, true));
            }
            Action::SessionUp { conn } => {
                assert_eq!(self.devs[d].session, None, "two sessions at once");
                self.devs[d].session = Some(conn);
            }
            // No connection of this network dies silently, so every probe is answered.
            Action::Probe { conn } => assert_eq!(self.devs[d].session, Some(conn)),
            Action::SessionDown { conn, .. } => {
                assert_eq!(self.devs[d].session, Some(conn));
                self.devs[d].session = None;
            }
        }
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Learn(d) => {
                let addrs = self.devs[d].peer_addrs.clone();
                self.step(d, |l, c| l.set_addresses(&addrs, true, c));
            }
            Ev::NetworkChange(d) => self.step(d, |l, c| l.network_changed(c)),
            Ev::Tick(d) => self.step(d, |l, c| l.tick(c)),
            Ev::DialerConnected(g) => {
                let c = &self.conns[g];
                let d = c.dialer;
                if !c.closed[d] {
                    let id = c.ids[d].unwrap();
                    self.step(d, |l, ctx| l.attempt_connected(id, ctx));
                }
            }
            Ev::DialFailed(g) => {
                let d = self.conns[g].dialer;
                if !self.conns[g].closed[d] {
                    self.conns[g].closed[d] = true;
                    let id = self.conns[g].ids[d].unwrap();
                    self.step(d, |l, ctx| l.attempt_failed(id, ctx));
                }
            }
            Ev::ListenerHandshake(g) => {
                let d = 1 - self.conns[g].dialer;
                if self.conns[g].closed[d] {
                    return; // the dialer's close arrived first: the handshake failed
                }
                let id = self.devs[d].ids.next_id();
                self.conns[g].ids[d] = Some(id);
                self.conns[g].handshaked_at_listener = Some(self.now);
                self.devs[d].by_id.insert(id, g);
                self.push(self.now + 5_000, Ev::HelloTimeout(g));
                let via = self.conns[g].via;
                self.step(d, |l, ctx| l.inbound_authenticated(id, via, ctx));
            }
            Ev::HelloAtListener(g) => {
                let d = 1 - self.conns[g].dialer;
                match self.conns[g].handshaked_at_listener {
                    None if !self.conns[g].closed[d] => {
                        // Data cannot be processed before the handshake: retry shortly.
                        self.push(self.now + 1, Ev::HelloAtListener(g));
                        return;
                    }
                    _ => {}
                }
                if self.conns[g].closed[d] {
                    return;
                }
                self.conns[g].listener_ready = true;
                // The listener answers with its own Hello when it accepts the stream.
                let at = self.now + self.lat();
                self.push(at, Ev::HelloAtDialer(g));
                let id = self.conns[g].ids[d].unwrap();
                self.step(d, |l, ctx| l.hello_received(id, ctx));
            }
            Ev::HelloAtDialer(g) => {
                let d = self.conns[g].dialer;
                if !self.conns[g].closed[d] {
                    let id = self.conns[g].ids[d].unwrap();
                    self.step(d, |l, ctx| l.hello_received(id, ctx));
                }
            }
            Ev::CloseAt(d, g, dup) => {
                if self.conns[g].closed[d] {
                    return;
                }
                self.conns[g].closed[d] = true;
                let Some(id) = self.conns[g].ids[d] else {
                    return; // never saw the connection
                };
                let end = if dup {
                    ConnEnd::Duplicate
                } else {
                    ConnEnd::Other
                };
                self.step(d, |l, ctx| l.closed(id, end, ctx));
            }
            Ev::HelloTimeout(g) => {
                let d = 1 - self.conns[g].dialer;
                if self.conns[g].closed[d] || self.conns[g].listener_ready {
                    return;
                }
                self.conns[g].closed[d] = true;
                let at = self.now + self.lat();
                self.push(at, Ev::CloseAt(1 - d, g, false));
                let id = self.conns[g].ids[d].unwrap();
                self.step(d, |l, ctx| l.closed(id, ConnEnd::Other, ctx));
            }
        }
    }

    fn run(&mut self, until: u64) {
        let mut steps = 0u32;
        while let Some(std::cmp::Reverse((at, _, ev))) = self.queue.pop() {
            if at > until {
                break;
            }
            steps += 1;
            assert!(steps < 100_000, "simulation does not settle");
            self.now = at;
            self.handle(ev);
        }
    }
}

#[derive(Debug, Clone)]
struct Scenario {
    seed: u64,
    max_lat: u64,
    lo_reach: Vec<Reach>,
    hi_reach: Vec<Reach>,
    lo_learn: u64,
    hi_learn: u64,
    short_grace: bool,
    net_change: Option<(usize, u64)>,
}

fn reach() -> impl Strategy<Value = Reach> {
    (any::<bool>(), any::<bool>()).prop_map(|(udp, tcp)| Reach { udp, tcp })
}

fn scenario() -> impl Strategy<Value = Scenario> {
    (
        any::<u64>(),
        1u64..400,
        proptest::collection::vec(reach(), 1..4),
        proptest::collection::vec(reach(), 1..4),
        0u64..8_000,
        0u64..8_000,
        any::<bool>(),
        proptest::option::of((0usize..2, 0u64..10_000)),
    )
        .prop_filter("some direction reachable", |s| {
            s.2.iter().chain(&s.3).any(|r| r.udp || r.tcp)
        })
        .prop_map(
            |(seed, max_lat, lo_reach, hi_reach, lo_learn, hi_learn, short_grace, net_change)| {
                Scenario {
                    seed,
                    max_lat,
                    lo_reach,
                    hi_reach,
                    lo_learn,
                    hi_learn,
                    short_grace,
                    net_change,
                }
            },
        )
}

fn build(s: &Scenario) -> Sim {
    let mut timing = DialTiming::default();
    if s.short_grace {
        // Both sides dial at (almost) the same moment.
        timing.hi_grace_ms = 0;
        timing.hi_jitter_ms = 50;
    }
    let dev = |lo: bool, n: usize, reach: &[Reach], seed: u64| Dev {
        link: PeerLink::new(lo, timing),
        ids: ConnIds::default(),
        rng: SplitMix::new(seed),
        session: None,
        by_id: BTreeMap::new(),
        peer_addrs: (0..n as u16)
            .map(|i| addr(i + if lo { 0 } else { 100 }))
            .collect(),
        reachable: reach.to_vec(),
        dialed_reachable: false,
        round_start: 0,
        tcp_dials: 0,
    };
    let mut sim = Sim {
        now: 0,
        seq: 0,
        queue: BinaryHeap::new(),
        devs: [
            dev(true, s.lo_reach.len(), &s.lo_reach, s.seed ^ 1),
            dev(false, s.hi_reach.len(), &s.hi_reach, s.seed ^ 2),
        ],
        conns: Vec::new(),
        net: SplitMix::new(s.seed),
        max_lat: s.max_lat,
    };
    sim.push(s.lo_learn, Ev::Learn(LO));
    sim.push(s.hi_learn, Ev::Learn(HI));
    if let Some((d, t)) = s.net_change {
        sim.push(t, Ev::NetworkChange(d));
    }
    sim
}

fn check_converged(sim: &Sim) -> Result<(), TestCaseError> {
    let lo = &sim.devs[LO];
    let hi = &sim.devs[HI];
    let (Some(ls), Some(hs)) = (lo.session, hi.session) else {
        return Err(TestCaseError::fail(format!(
            "no session: lo {:?} hi {:?}",
            lo.session, hi.session
        )));
    };
    let lg = lo.by_id[&ls];
    let hg = hi.by_id[&hs];
    prop_assert_eq!(lg, hg, "both sides keep the same connection");
    prop_assert_eq!(
        lo.link.conn_ids(),
        vec![ls],
        "lo keeps exactly one connection"
    );
    prop_assert_eq!(
        hi.link.conn_ids(),
        vec![hs],
        "hi keeps exactly one connection"
    );
    if lo.dialed_reachable {
        prop_assert_eq!(sim.conns[lg].dialer, LO, "the lo-dialed connection wins");
    }
    // Every other connection is closed on both sides.
    for (g, c) in sim.conns.iter().enumerate() {
        if g != lg {
            for d in [LO, HI] {
                prop_assert!(
                    c.ids[d].is_none() || c.closed[d],
                    "conn {} open at {}",
                    g,
                    d
                );
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// Whatever the delays, learning times and reachability over UDP and TCP: both sides end with
    /// one and the same connection, and it is the lo-dialed one whenever lo could reach hi. Where
    /// UDP works for both, nobody dials over TCP.
    #[test]
    fn converges_to_one_connection(s in scenario()) {
        let mut sim = build(&s);
        sim.run(3_600_000);
        check_converged(&sim)?;
        if [&s.lo_reach, &s.hi_reach].iter().all(|r| r.iter().any(|r| r.udp)) {
            prop_assert_eq!(sim.devs[LO].tcp_dials + sim.devs[HI].tcp_dials, 0);
        }
    }

    /// Simultaneous dials (both learn at the same instant, hi has no grace): always lo's.
    #[test]
    fn simultaneous_dials_keep_lo(seed in any::<u64>(), max_lat in 1u64..400, t in 0u64..1000) {
        let s = Scenario {
            seed,
            max_lat,
            lo_reach: vec![UDP_ONLY],
            hi_reach: vec![UDP_ONLY],
            lo_learn: t,
            hi_learn: t,
            short_grace: true,
            net_change: None,
        };
        let mut sim = build(&s);
        sim.run(3_600_000);
        check_converged(&sim)?;
        prop_assert_eq!(sim.conns[sim.devs[LO].by_id[&sim.devs[LO].session.unwrap()]].dialer, LO);
    }
}

#[test]
fn simulation_covers_simultaneous_dials() {
    // Make sure the proptest scenarios actually exercise the race: with no grace, both dial.
    let mut both = 0;
    for seed in 0..200 {
        let s = Scenario {
            seed,
            max_lat: 200,
            lo_reach: vec![UDP_ONLY],
            hi_reach: vec![UDP_ONLY],
            lo_learn: 0,
            hi_learn: 0,
            short_grace: true,
            net_change: None,
        };
        let mut sim = build(&s);
        sim.run(3_600_000);
        if sim.conns.iter().any(|c| c.dialer == HI) && sim.conns.iter().any(|c| c.dialer == LO) {
            both += 1;
        }
        assert_eq!(
            sim.conns[sim.devs[LO].by_id[&sim.devs[LO].session.unwrap()]].dialer,
            LO
        );
    }
    assert!(both > 100, "race exercised {both} times");
}

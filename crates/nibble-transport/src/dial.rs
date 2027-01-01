// SPDX-License-Identifier: GPL-3.0-or-later
//! The dial rule and deduplication of docs/protocol/03 §3.4, as a pure, deterministic,
//! sans-I/O state machine per peer ([`PeerLink`]).
//!
//! Time (`now_ms`, any monotonic clock) and randomness ([`Rng`]) are inputs; outputs are
//! [`Action`]s that the async connection manager executes in order. The same inputs always
//! give the same outputs, so the rules can be tested exhaustively (unit tests and a proptest
//! simulation of two devices over a network with arbitrary delays, below).
//!
//! Rules implemented (numbers as in 03 §3.4):
//! 1. `lo` starts a dial round as soon as it has an address, no session, no ready connection and
//!    no round in progress (and its backoff timer, if any, has expired).
//! 2. `hi` arms a timer of 3 s + U(0, 1) s when it learns an address (or after a session ended,
//!    or after a failed round; then at least the backoff). When it fires, `hi` dials only if it
//!    has no session and no handshake from `lo` is in progress (an authenticated inbound
//!    connection that is not ready yet, or a pre-auth inbound handshake from one of `lo`'s
//!    addresses, reported with [`PeerLink::set_inbound_handshake`]); otherwise it re-arms.
//!    The pre-auth part of that deferral is capped (SR2-04): once `hi` has deferred for one
//!    handshake deadline ([`PeerLink::with_inbound_defer_cap`], 10 s by default), so at most
//!    grace + 10 s after the timer was armed, it dials even if such a handshake is still in
//!    flight. Spoofed `Initial`s from `lo`'s address therefore cannot stop `hi` from dialing.
//! 3. A round tries every candidate address, most recently successful first, one new attempt
//!    every 250 ms while none has completed. The first to complete wins. If none has completed
//!    after 2 s (0.5 s if TCP was the way that worked last), the same addresses are also tried over
//!    TCP (03 §3.9), at the same pace. An address whose UDP attempt has failed by then answered
//!    (UDP works there), so it is not tried over TCP.
//! 4. On the winner the dialer sends `Hello` ([`Action::SendHello`]): from then on the connection
//!    is *ready* for the dialer. The other attempts are closed with `DUPLICATE_CONNECTION`.
//!    For the listener a connection is ready when the dialer's `Hello` arrived. A listener never
//!    closes a connection that is not ready because of deduplication.
//! 5. When a connection becomes ready while another one is ready or established: different
//!    dialers → keep the one dialed by `lo`; same dialer → keep the one that became ready
//!    later. The loser is closed with `DUPLICATE_CONNECTION`. A `hi` whose round is still
//!    running stops it when a `lo`-dialed connection becomes ready (its own attempts would lose
//!    anyway); `lo` never stops its round because of an inbound connection, so simultaneous
//!    dials converge to the `lo`-dialed connection.
//! 6. After a session ends (other than `UNPAIRED` / `DUPLICATE_CONNECTION`) or a round fails,
//!    the next round waits an exponential backoff: 1 s doubling to 5 min, ±20 % jitter. The
//!    failure count resets on a network change, after a session that stayed up for 60 s, and when
//!    discovery reports an address that is not yet a candidate (at most once per 60 s).
//!
//! Local policy for `lo`, against a dead session: `hi` only dials when it has no session, so a
//! connection from `hi` that loses rule 5 against an established one hints that the latter is
//! dead. `lo` then has it probed ([`Action::Probe`]); if nothing answers, the manager reports
//! [`PeerLink::probe_failed`] before the close, and `lo` dials again without backoff.
//!
//! A session is a connection that is established (both `Hello`s) and kept;
//! [`Action::SessionUp`] / [`Action::SessionDown`] report it to the layer above.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;

/// Default cap of `hi`'s deferral for a pre-auth inbound handshake: the 10 s handshake
/// deadline (07 §7.3).
pub const DEFAULT_INBOUND_DEFER_CAP_MS: u64 = 10_000;

/// A connection, unique per transport (the manager allocates them, see [`ConnIds`]).
pub type ConnId = u64;

/// How the QUIC packets of a connection travel (03 §3.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Via {
    /// UDP datagrams.
    #[default]
    Udp,
    /// Inside a TCP connection.
    Tcp,
}

impl std::fmt::Display for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Via::Udp => "UDP",
            Via::Tcp => "TCP",
        })
    }
}

/// Allocator of [`ConnId`]s.
#[derive(Debug, Default, Clone)]
pub struct ConnIds(u64);

impl ConnIds {
    /// The next id (starting at 1).
    pub fn next_id(&mut self) -> ConnId {
        self.0 += 1;
        self.0
    }
}

/// Uniform randomness for jitter.
pub trait Rng {
    /// A uniform value in `0..n` (`0` if `n == 0`).
    fn below(&mut self, n: u64) -> u64;
}

/// A small deterministic PRNG (SplitMix64) for jitter. Not for secrets.
#[derive(Debug, Clone)]
pub struct SplitMix(u64);

impl SplitMix {
    /// Seeded generator.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Seeded from the process's hash randomness (good enough for jitter).
    pub fn from_entropy() -> Self {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0x6e69_6262_6c65);
        Self(h.finish())
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

impl Rng for SplitMix {
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

/// Timing of the dial rule (03 §3.4, 07 §7.1). Defaults are the spec values; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialTiming {
    /// `hi`'s grace period before it dials.
    pub hi_grace_ms: u64,
    /// Uniform jitter added to the grace period.
    pub hi_jitter_ms: u64,
    /// Delay between parallel attempts of one round.
    pub stagger_ms: u64,
    /// TCP attempts start this long after the round if no attempt has completed.
    pub tcp_delay_ms: u64,
    /// The same when the peer's last session used TCP.
    pub tcp_delay_again_ms: u64,
    /// First backoff delay.
    pub backoff_initial_ms: u64,
    /// Backoff cap.
    pub backoff_max_ms: u64,
    /// Backoff jitter, ± percent.
    pub backoff_jitter_pct: u64,
    /// A new discovered address resets the backoff at most once per this interval.
    pub new_addr_reset_interval_ms: u64,
    /// A session that stayed up this long resets the failure count when it ends.
    pub stable_session_ms: u64,
}

impl Default for DialTiming {
    fn default() -> Self {
        Self {
            hi_grace_ms: 3_000,
            hi_jitter_ms: 1_000,
            stagger_ms: 250,
            tcp_delay_ms: 2_000,
            tcp_delay_again_ms: 500,
            backoff_initial_ms: 1_000,
            backoff_max_ms: 300_000,
            backoff_jitter_pct: 20,
            new_addr_reset_interval_ms: 60_000,
            stable_session_ms: 60_000,
        }
    }
}

impl DialTiming {
    /// The backoff delay after `failures` previous failures: `initial · 2^failures`, capped,
    /// with ± jitter.
    pub fn backoff_ms(&self, failures: u32, rng: &mut dyn Rng) -> u64 {
        let base = self
            .backoff_initial_ms
            .saturating_mul(1u64 << failures.min(40))
            .min(self.backoff_max_ms);
        let pct = self.backoff_jitter_pct.min(100);
        let factor = 100 - pct + rng.below(2 * pct + 1);
        base.saturating_mul(factor) / 100
    }

    fn grace_ms(&self, rng: &mut dyn Rng) -> u64 {
        self.hi_grace_ms + rng.below(self.hi_jitter_ms + 1)
    }
}

/// How a connection ended, as far as the dial rule cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnEnd {
    /// Closed with `DUPLICATE_CONNECTION` (by the peer): no backoff.
    Duplicate,
    /// Closed with `UNPAIRED`: never reconnect.
    Unpaired,
    /// Anything else (error, timeout, `NO_ERROR`, local close): backoff applies.
    Other,
}

/// Why a session went down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownReason {
    /// Deduplication replaced it with another connection to the same peer.
    Replaced,
    /// The connection ended.
    Ended(ConnEnd),
}

/// What the manager must do, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start a dial attempt (QUIC handshake) with id `conn` to `addr`.
    Dial {
        /// Allocated id.
        conn: ConnId,
        /// Target.
        addr: SocketAddr,
        /// Over UDP or TCP.
        via: Via,
    },
    /// The attempt `conn` won its round: open the control stream and send `Hello`.
    SendHello {
        /// The winner.
        conn: ConnId,
    },
    /// Close `conn` with `DUPLICATE_CONNECTION` (an abandoned attempt, or the loser of
    /// deduplication). An attempt still handshaking is abandoned. The link forgets `conn`.
    CloseDuplicate {
        /// The connection.
        conn: ConnId,
    },
    /// `conn` was kept against a newer connection from `hi`, which may mean that `conn` is dead:
    /// ping it and close it if nothing arrives (only emitted by `lo`).
    Probe {
        /// The kept, established connection.
        conn: ConnId,
    },
    /// `conn` is now the session with the peer (established and kept).
    SessionUp {
        /// The session's connection.
        conn: ConnId,
    },
    /// The session on `conn` ended.
    SessionDown {
        /// The former session's connection.
        conn: ConnId,
        /// Why.
        reason: DownReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Our dial attempt, handshake in progress.
    Connecting,
    /// Handshake done, not ready (inbound waiting for the dialer's `Hello`).
    Handshaked,
    /// Ready (03 §3.4 rule 4) with this readiness sequence number; not yet established.
    Ready(u64),
    /// Established (both `Hello`s), readiness sequence number.
    Established(u64),
}

#[derive(Debug, Clone, Copy)]
struct Conn {
    we_dialed: bool,
    via: Via,
    phase: Phase,
    addr: Option<SocketAddr>,
    since_ms: u64,
    /// The probe found it dead.
    dead: bool,
}

impl Conn {
    fn ready_seq(&self) -> Option<u64> {
        match self.phase {
            Phase::Ready(s) | Phase::Established(s) => Some(s),
            _ => None,
        }
    }
}

/// The addresses still to try over UDP or TCP, and when the next one is due.
#[derive(Debug, Clone)]
struct Lane {
    via: Via,
    pending: VecDeque<SocketAddr>,
    next_at: u64,
}

#[derive(Debug, Clone)]
struct Round {
    lanes: [Lane; 2],
    attempts: BTreeSet<ConnId>,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    addr: SocketAddr,
    last_success: Option<u64>,
}

/// Inputs that every method needs.
pub struct Ctx<'a> {
    /// Monotonic time in milliseconds.
    pub now_ms: u64,
    /// Jitter source.
    pub rng: &'a mut dyn Rng,
    /// Connection id allocator shared by all peers and inbound connections.
    pub ids: &'a mut ConnIds,
}

impl std::fmt::Debug for Ctx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx").field("now_ms", &self.now_ms).finish()
    }
}

/// Dial and dedup state for one peer.
#[derive(Debug, Clone)]
pub struct PeerLink {
    timing: DialTiming,
    we_are_lo: bool,
    candidates: Vec<Candidate>,
    conns: BTreeMap<ConnId, Conn>,
    session: Option<ConnId>,
    round: Option<Round>,
    /// `lo`: earliest time of the next round (`None` = now). `hi`: when the grace/backoff timer
    /// fires (`None` = not armed).
    timer: Option<u64>,
    failures: u32,
    last_addr_reset: Option<u64>,
    inbound_handshake: bool,
    /// `hi`: when the timer first fired and the dial was deferred (reset when a round starts or
    /// a session is established).
    deferred_since: Option<u64>,
    /// `hi`: the longest a pre-auth inbound handshake may defer the dial (SR2-04).
    defer_cap_ms: u64,
    ready_seq: u64,
    /// The last session used TCP.
    tcp_last: bool,
    unpaired: bool,
    out: Vec<Action>,
}

impl PeerLink {
    /// Link to a peer; `we_are_lo` if our device ID is the smaller one (00, byte-wise).
    pub fn new(we_are_lo: bool, timing: DialTiming) -> Self {
        Self {
            timing,
            we_are_lo,
            candidates: Vec::new(),
            conns: BTreeMap::new(),
            session: None,
            round: None,
            timer: None,
            failures: 0,
            last_addr_reset: None,
            inbound_handshake: false,
            deferred_since: None,
            defer_cap_ms: DEFAULT_INBOUND_DEFER_CAP_MS,
            ready_seq: 0,
            tcp_last: false,
            unpaired: false,
            out: Vec::new(),
        }
    }

    /// Cap how long a pre-auth inbound handshake ([`set_inbound_handshake`](Self::set_inbound_handshake))
    /// may defer `hi`'s dial after its timer fired: one handshake deadline (03 §3.4, SR2-04).
    /// The transport passes its configured handshake deadline.
    pub fn with_inbound_defer_cap(mut self, cap_ms: u64) -> Self {
        self.defer_cap_ms = cap_ms;
        self
    }

    /// Are we `lo` for this pair?
    pub fn we_are_lo(&self) -> bool {
        self.we_are_lo
    }

    /// The current session's connection.
    pub fn session(&self) -> Option<ConnId> {
        self.session
    }

    /// Consecutive failures counted for the backoff.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Is a dial round in progress?
    pub fn dialing(&self) -> bool {
        self.round.is_some()
    }

    /// The candidate addresses, in dial order.
    pub fn candidates(&self) -> Vec<SocketAddr> {
        self.candidates.iter().map(|c| c.addr).collect()
    }

    /// Connections the link knows (attempts, inbound, ready, session).
    pub fn conn_ids(&self) -> Vec<ConnId> {
        self.conns.keys().copied().collect()
    }

    /// Does the link know `conn`?
    pub fn knows(&self, conn: ConnId) -> bool {
        self.conns.contains_key(&conn)
    }

    /// Did we dial `conn`?
    pub fn we_dialed(&self, conn: ConnId) -> Option<bool> {
        self.conns.get(&conn).map(|c| c.we_dialed)
    }

    /// When [`tick`](Self::tick) must be called next, if anything is pending.
    pub fn next_wakeup(&self) -> Option<u64> {
        let round = self.round.as_ref().and_then(|r| {
            let due = r.lanes.iter().filter(|l| !l.pending.is_empty());
            due.map(|l| l.next_at).min()
        });
        // A timer matters only while a round could start (otherwise it cannot fire).
        let timer = if self.can_start_round() {
            self.timer
        } else {
            None
        };
        match (round, timer) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn take(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.out)
    }

    fn has_ready(&self) -> bool {
        self.conns.values().any(|c| c.ready_seq().is_some())
    }

    /// An authenticated inbound connection from `lo` that is not ready yet (bounded by the
    /// `Hello` timeout, so it may defer `hi` without a cap).
    fn inbound_authenticated_pending(&self) -> bool {
        self.conns
            .values()
            .any(|c| !c.we_dialed && c.phase == Phase::Handshaked)
    }

    fn can_start_round(&self) -> bool {
        !self.unpaired && !self.candidates.is_empty() && self.round.is_none() && !self.has_ready()
    }

    fn arm_hi(&mut self, ctx: &mut Ctx<'_>, at_least_ms: u64) {
        let grace = self.timing.grace_ms(ctx.rng);
        self.timer = Some(ctx.now_ms + grace.max(at_least_ms));
    }

    /// Replace the candidate addresses (already filtered to local scope). `from_discovery`:
    /// they come from a discovery result, so a new one may reset the backoff (rule 6).
    pub fn set_addresses(
        &mut self,
        addrs: &[SocketAddr],
        from_discovery: bool,
        ctx: &mut Ctx<'_>,
    ) -> Vec<Action> {
        let mut seen = BTreeSet::new();
        let addrs: Vec<SocketAddr> = addrs.iter().copied().filter(|a| seen.insert(*a)).collect();
        let known: BTreeSet<SocketAddr> = self.candidates.iter().map(|c| c.addr).collect();
        let new: Vec<SocketAddr> = addrs
            .iter()
            .copied()
            .filter(|a| !known.contains(a))
            .collect();
        let mut next: Vec<Candidate> = addrs
            .iter()
            .map(|a| Candidate {
                addr: *a,
                last_success: self
                    .candidates
                    .iter()
                    .find(|c| c.addr == *a)
                    .and_then(|c| c.last_success),
            })
            .collect();
        // Most recently successful first; the rest in the given order (stable sort).
        next.sort_by_key(|c| std::cmp::Reverse(c.last_success));
        self.candidates = next;
        if let Some(r) = self.round.as_mut() {
            for l in &mut r.lanes {
                l.pending.retain(|a| addrs.contains(a));
                l.pending.extend(new.iter().copied());
            }
        }
        let reset_allowed = self
            .last_addr_reset
            .is_none_or(|t| ctx.now_ms.saturating_sub(t) >= self.timing.new_addr_reset_interval_ms);
        if from_discovery && !new.is_empty() && reset_allowed && !known.is_empty() {
            self.last_addr_reset = Some(ctx.now_ms);
            self.reset_backoff(ctx);
        } else if !self.we_are_lo
            && !addrs.is_empty()
            && self.timer.is_none()
            && self.session.is_none()
            && self.round.is_none()
        {
            self.arm_hi(ctx, 0);
        }
        self.evaluate(ctx);
        self.take()
    }

    fn reset_backoff(&mut self, ctx: &mut Ctx<'_>) {
        self.failures = 0;
        if self.we_are_lo {
            self.timer = None;
        } else if self.session.is_none() && self.round.is_none() {
            self.arm_hi(ctx, 0);
        }
    }

    /// The local network changed: the backoff resets (rule 6).
    pub fn network_changed(&mut self, ctx: &mut Ctx<'_>) -> Vec<Action> {
        // Another network may let UDP through.
        self.tcp_last = false;
        self.reset_backoff(ctx);
        self.evaluate(ctx);
        self.take()
    }

    /// `hi` only: dial at the next opportunity without the grace period, once (02 §2.4: after
    /// pairing the first session should come up at once).
    pub fn skip_grace_once(&mut self, ctx: &mut Ctx<'_>) -> Vec<Action> {
        if !self.we_are_lo {
            self.timer = Some(ctx.now_ms);
        }
        self.evaluate(ctx);
        self.take()
    }

    /// Whether a pre-auth inbound handshake from one of the peer's addresses is in progress
    /// (`hi` does not dial while one is, rule 2).
    pub fn set_inbound_handshake(&mut self, pending: bool, ctx: &mut Ctx<'_>) -> Vec<Action> {
        self.inbound_handshake = pending;
        self.evaluate(ctx);
        self.take()
    }

    /// Time passed.
    pub fn tick(&mut self, ctx: &mut Ctx<'_>) -> Vec<Action> {
        self.evaluate(ctx);
        self.take()
    }

    /// Our dial attempt `conn` completed its handshake (the peer key is the pinned one).
    pub fn attempt_connected(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) -> Vec<Action> {
        let in_round = self
            .round
            .as_ref()
            .is_some_and(|r| r.attempts.contains(&conn));
        if !in_round {
            if self.conns.remove(&conn).is_some() {
                self.out.push(Action::CloseDuplicate { conn });
            }
            return self.take();
        }
        let round = self.round.take().expect("checked");
        for other in round.attempts.iter().copied().filter(|c| *c != conn) {
            self.conns.remove(&other);
            self.out.push(Action::CloseDuplicate { conn: other });
        }
        let addr = self.conns.get(&conn).and_then(|c| c.addr);
        if let Some(cand) = self.candidates.iter_mut().find(|c| Some(c.addr) == addr) {
            cand.last_success = Some(ctx.now_ms);
        }
        self.candidates
            .sort_by_key(|c| std::cmp::Reverse(c.last_success));
        self.ready_seq += 1;
        let seq = self.ready_seq;
        if let Some(c) = self.conns.get_mut(&conn) {
            c.phase = Phase::Ready(seq);
            c.since_ms = ctx.now_ms;
        }
        self.out.push(Action::SendHello { conn });
        self.dedup(conn, ctx);
        self.evaluate(ctx);
        self.take()
    }

    /// Our dial attempt `conn` failed (handshake error, pin failure, 10 s deadline).
    pub fn attempt_failed(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) -> Vec<Action> {
        if let Some(Conn {
            via: Via::Udp,
            addr: Some(addr),
            ..
        }) = self.conns.get(&conn)
            && let Some(r) = self.round.as_mut()
        {
            for l in r.lanes.iter_mut().filter(|l| l.via == Via::Tcp) {
                l.pending.retain(|a| a != addr);
            }
        }
        self.attempt_not_started(conn, ctx)
    }

    /// Our dial attempt `conn` was not made (too many at once, address out of scope). Unlike a
    /// failure this says nothing about UDP: the address is still tried over TCP.
    pub fn attempt_not_started(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) -> Vec<Action> {
        self.conns.remove(&conn);
        if let Some(r) = self.round.as_mut()
            && r.attempts.remove(&conn)
        {
            self.check_round_failed(ctx);
        }
        self.evaluate(ctx);
        self.take()
    }

    fn check_round_failed(&mut self, ctx: &mut Ctx<'_>) {
        let done = self
            .round
            .as_ref()
            .is_some_and(|r| r.attempts.is_empty() && r.lanes.iter().all(|l| l.pending.is_empty()));
        if done {
            self.round = None;
            if self.session.is_none() && !self.has_ready() {
                self.schedule_retry(ctx);
            }
        }
    }

    fn schedule_retry(&mut self, ctx: &mut Ctx<'_>) {
        let delay = self.timing.backoff_ms(self.failures, ctx.rng);
        self.failures = self.failures.saturating_add(1);
        if self.we_are_lo {
            self.timer = Some(ctx.now_ms + delay);
        } else {
            self.arm_hi(ctx, delay);
        }
    }

    /// An inbound connection `conn` completed its handshake and is authenticated as this peer.
    /// It is not ready until the dialer's `Hello` arrives ([`hello_received`](Self::hello_received)).
    pub fn inbound_authenticated(
        &mut self,
        conn: ConnId,
        via: Via,
        ctx: &mut Ctx<'_>,
    ) -> Vec<Action> {
        self.conns.insert(
            conn,
            Conn {
                we_dialed: false,
                via,
                phase: Phase::Handshaked,
                addr: None,
                since_ms: ctx.now_ms,
                dead: false,
            },
        );
        self.evaluate(ctx);
        self.take()
    }

    /// The peer's `Hello` arrived on `conn`. Listener: the connection is ready and established.
    /// Dialer: the ready connection is established.
    pub fn hello_received(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) -> Vec<Action> {
        let Some(c) = self.conns.get(&conn).copied() else {
            return self.take();
        };
        match (c.we_dialed, c.phase) {
            (false, Phase::Handshaked) => {
                self.ready_seq += 1;
                let seq = self.ready_seq;
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.phase = Phase::Ready(seq);
                }
                self.dedup(conn, ctx);
                self.establish(conn, ctx);
            }
            (true, Phase::Ready(_)) => self.establish(conn, ctx),
            _ => {}
        }
        self.evaluate(ctx);
        self.take()
    }

    fn establish(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) {
        let Some(c) = self.conns.get_mut(&conn) else {
            return; // lost deduplication
        };
        let Phase::Ready(seq) = c.phase else { return };
        c.phase = Phase::Established(seq);
        c.since_ms = ctx.now_ms;
        self.tcp_last = c.via == Via::Tcp;
        if let Some(old) = self.session.replace(conn)
            && old != conn
        {
            // Not reachable: dedup closed any other ready connection first.
            self.out.push(Action::SessionDown {
                conn: old,
                reason: DownReason::Replaced,
            });
        }
        self.timer = None;
        self.deferred_since = None;
        self.out.push(Action::SessionUp { conn });
    }

    /// Rule 5, when `conn` just became ready.
    fn dedup(&mut self, conn: ConnId, ctx: &mut Ctx<'_>) {
        let Some(new) = self.conns.get(&conn).copied() else {
            return;
        };
        let others: Vec<(ConnId, Conn)> = self
            .conns
            .iter()
            .filter(|(id, c)| **id != conn && c.ready_seq().is_some())
            .map(|(id, c)| (*id, *c))
            .collect();
        let new_by_lo = new.we_dialed == self.we_are_lo;
        let mut new_lost = false;
        let mut doubted = None;
        for (id, old) in others {
            let keep_new = if old.we_dialed != new.we_dialed {
                new_by_lo
            } else {
                true // same dialer: the later-ready one
            };
            if keep_new {
                self.close_dup(id);
            } else {
                new_lost = true;
                // Not established yet: the `Hello` timeout already covers it.
                if self.we_are_lo && matches!(old.phase, Phase::Established(_)) {
                    doubted = Some(id);
                }
            }
        }
        if new_lost {
            self.close_dup(conn);
            if let Some(conn) = doubted {
                self.out.push(Action::Probe { conn });
            }
            return;
        }
        // `hi` stops its own round once a lo-dialed connection is ready.
        if !self.we_are_lo
            && new_by_lo
            && let Some(r) = self.round.take()
        {
            for a in r.attempts {
                if self.conns.remove(&a).is_some() {
                    self.out.push(Action::CloseDuplicate { conn: a });
                }
            }
        }
        let _ = ctx;
    }

    fn close_dup(&mut self, conn: ConnId) {
        self.conns.remove(&conn);
        self.out.push(Action::CloseDuplicate { conn });
        if self.session == Some(conn) {
            self.session = None;
            self.out.push(Action::SessionDown {
                conn,
                reason: DownReason::Replaced,
            });
        }
    }

    /// Nothing answered the probe of `conn`: its end, reported next with
    /// [`closed`](Self::closed), is not followed by a backoff.
    pub fn probe_failed(&mut self, conn: ConnId) {
        if let Some(c) = self.conns.get_mut(&conn) {
            c.dead = true;
        }
    }

    /// `conn` was closed (by the peer, by an error, or by the manager for a reason other than
    /// an [`Action::CloseDuplicate`] it was told to execute).
    pub fn closed(&mut self, conn: ConnId, end: ConnEnd, ctx: &mut Ctx<'_>) -> Vec<Action> {
        let Some(c) = self.conns.remove(&conn) else {
            return self.take();
        };
        if let Some(r) = self.round.as_mut()
            && r.attempts.remove(&conn)
        {
            self.check_round_failed(ctx);
            self.evaluate(ctx);
            return self.take();
        }
        let was_session = self.session == Some(conn);
        if was_session {
            self.session = None;
            self.out.push(Action::SessionDown {
                conn,
                reason: DownReason::Ended(end),
            });
        }
        if c.ready_seq().is_some() && !self.has_ready() {
            match end {
                ConnEnd::Unpaired => self.unpaired = true,
                ConnEnd::Duplicate => {
                    if self.we_are_lo {
                        self.timer = None;
                    } else {
                        self.arm_hi(ctx, 0);
                    }
                }
                // `hi` has just dialed us, so it is there: dial at once (only `lo` probes).
                ConnEnd::Other if c.dead => self.timer = None,
                ConnEnd::Other => {
                    let stable = matches!(c.phase, Phase::Established(_))
                        && ctx.now_ms.saturating_sub(c.since_ms) >= self.timing.stable_session_ms;
                    if stable {
                        self.failures = 0;
                    }
                    self.schedule_retry(ctx);
                }
            }
        }
        self.evaluate(ctx);
        self.take()
    }

    /// Start rounds and attempts that are due.
    fn evaluate(&mut self, ctx: &mut Ctx<'_>) {
        if self.unpaired {
            return;
        }
        if self.can_start_round() {
            if self.we_are_lo {
                if self.timer.is_none_or(|t| ctx.now_ms >= t) {
                    self.timer = None;
                    self.start_round(ctx);
                }
            } else if let Some(t) = self.timer
                && ctx.now_ms >= t
            {
                self.timer = None;
                if self.session.is_none() {
                    let since = *self.deferred_since.get_or_insert(ctx.now_ms);
                    let cap_at = since.saturating_add(self.defer_cap_ms);
                    let preauth_defers = self.inbound_handshake && ctx.now_ms < cap_at;
                    if self.inbound_authenticated_pending() {
                        self.arm_hi(ctx, 0);
                    } else if preauth_defers {
                        // Re-arm, but fire no later than the cap (SR2-04).
                        self.arm_hi(ctx, 0);
                        self.timer = self.timer.map(|t| t.min(cap_at));
                    } else {
                        self.start_round(ctx);
                    }
                }
            }
        }
        self.advance_round(ctx);
    }

    fn start_round(&mut self, ctx: &mut Ctx<'_>) {
        self.deferred_since = None;
        let lane = |via, delay| Lane {
            via,
            pending: self.candidates.iter().map(|c| c.addr).collect(),
            next_at: ctx.now_ms + delay,
        };
        let tcp_delay = if self.tcp_last {
            self.timing.tcp_delay_again_ms
        } else {
            self.timing.tcp_delay_ms
        };
        self.round = Some(Round {
            lanes: [lane(Via::Udp, 0), lane(Via::Tcp, tcp_delay)],
            attempts: BTreeSet::new(),
        });
    }

    fn advance_round(&mut self, ctx: &mut Ctx<'_>) {
        let Some(r) = self.round.as_mut() else { return };
        for lane in &mut r.lanes {
            // A new attempt every stagger interval while none has completed.
            while ctx.now_ms >= lane.next_at
                && let Some(addr) = lane.pending.pop_front()
            {
                let (conn, via) = (ctx.ids.next_id(), lane.via);
                r.attempts.insert(conn);
                lane.next_at = ctx.now_ms + self.timing.stagger_ms;
                self.conns.insert(
                    conn,
                    Conn {
                        we_dialed: true,
                        via,
                        phase: Phase::Connecting,
                        addr: Some(addr),
                        since_ms: ctx.now_ms,
                        dead: false,
                    },
                );
                self.out.push(Action::Dial { conn, addr, via });
            }
        }
        // A round with nothing left to try and no attempt alive failed.
        self.check_round_failed(ctx);
    }
}

#[cfg(test)]
mod tests;

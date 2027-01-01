// SPDX-License-Identifier: GPL-3.0-or-later
//! A deterministic in-memory simulation of pairing: one [`Responder`] and up to
//! [`CLIENTS`] initiators (real [`Initiator`] machines for clients holding a URI, raw frame
//! injection for attackers) over a network that delivers, drops, reorders and splices frames.
//! Used by the proptest in this crate and by the `pairing_sm` fuzz target (feature `sim`).
//!
//! [`run`] panics if an invariant breaks:
//! - no panic in either state machine on any input sequence;
//! - R sends nothing before a `PairRequest` on that connection passed the MAC check, except a
//!   `PairReject` with `AUTH_FAILED`, `BAD_REQUEST` or `UNSUPPORTED_VERSION` (02 §2.4), and
//!   `PairAccept` only for a request whose `mac_I` is valid for the window's current secret under
//!   R's `E` of that connection;
//! - each secret is accepted at most once (single use), and each window has at most one success;
//! - R stores a peer only after it sent `PairAccept` on that connection and then received a
//!   `PairComplete` there;
//! - I stores R only after it received a genuine `PairAccept` (made by R for that very
//!   connection, not spliced, replayed or injected);
//! - R never tracks more than `max_connections` connections, and never names a connection it
//!   does not know;
//! - failed requests never change a link window's secret;
//! - with a code: R sends its share once per connection and nothing else before the check;
//!   `PairAccept` only if initiator and responder hold the same current code, on the same
//!   connection, and every message in between arrived unchanged; every answer that tells a guess
//!   was wrong is counted, replaces the code, and nothing else does; the third closes the window
//!   and locks codes out; I makes at most one guess and says who it is only after R's proof.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use nibble_crypto::{
    ChannelBinding, CodeInitiator, DiscKey, Identity, PairingCode, PairingSecret, PairingTranscript,
};
use nibble_proto::v1::{
    DeviceKind, PairAccept, PairComplete, PairConfirm, PairEnvelope, PairReject, PairRejectReason,
    PairRequest, PairShare, pair_envelope,
};
use nibble_transport::{CloseCode, PairDialError};

use super::{
    ConnId, Initiator, InitiatorOutput, LocalInfo, OpenError, PairClose, PairingPolicy, Responder,
    ResponderEvent, ResponderOutput, SecretSource, WindowEnd,
};

/// Number of simulated clients. 0 and 1 are honest (they scan the current URI or type the current
/// code), 2 uses a wrong secret or code, 3 the very first one (of an earlier window).
pub const CLIENTS: u8 = 4;
/// Steps per scenario at most.
pub const MAX_STEPS: usize = 200;

/// Which MAC an injected frame carries.
#[derive(Debug, Clone, Copy)]
pub enum MacSel {
    /// Arbitrary bytes.
    Random(u8),
    /// A MAC computed correctly but with a secret that neither R nor any client holds.
    WrongSecret,
    /// A MAC recorded on another connection (replay / splice).
    Replay,
    /// The right length minus one.
    Short,
}

/// Which PAKE share an injected frame carries.
#[derive(Debug, Clone, Copy)]
pub enum ShareSel {
    /// Arbitrary bytes (rarely a group element; `0` is the identity).
    Random(u8),
    /// A valid element: the attacker's own run with a guessed code.
    Attacker,
    /// The last share seen on any connection (replay, reflection, splice).
    Replay,
    /// The right length minus one.
    Short,
}

/// An injected frame.
#[derive(Debug, Clone)]
pub enum FrameSel {
    /// A `PairRequest` with a share.
    CodeRequest {
        /// Version.
        v: u32,
        /// Share.
        share: ShareSel,
    },
    /// A `PairShare`.
    Share(ShareSel),
    /// A `PairConfirm`.
    Confirm(MacSel),
    /// A `PairComplete` with this `disc_key` length.
    CodeComplete(u8),
    /// A `PairRequest`.
    Request {
        /// Version.
        v: u32,
        /// MAC.
        mac: MacSel,
        /// Name length (0..=80).
        name_len: u8,
        /// `disc_key` length (31..=33 mapped from this).
        disc_len: u8,
    },
    /// A `PairAccept`.
    Accept {
        /// MAC.
        mac: MacSel,
        /// `disc_key` length.
        disc_len: u8,
    },
    /// `PairComplete`.
    Complete,
    /// `PairReject` with this raw reason.
    Reject(i32),
    /// An empty envelope.
    Empty,
}

/// One simulation step. Indices are taken modulo the number of live items.
#[derive(Debug, Clone)]
pub enum Step {
    /// The user opens a window on R.
    Open,
    /// The user opens a window with a code.
    OpenCode,
    /// The user cancels it.
    Cancel,
    /// Time passes (`ms * 64` milliseconds).
    Advance(u16),
    /// A client connects; `spliced` gives I and R different `E` (a relay in the middle).
    Connect {
        /// Client.
        client: u8,
        /// Splice.
        spliced: bool,
    },
    /// Deliver the next frame of a connection (towards R or towards I).
    Deliver {
        /// Connection index.
        conn: u8,
        /// Direction.
        to_r: bool,
    },
    /// Deliver everything pending on a connection, both ways, until it is quiet.
    Flush {
        /// Connection index.
        conn: u8,
    },
    /// Drop the next frame of a connection.
    Drop {
        /// Connection index.
        conn: u8,
        /// Direction.
        to_r: bool,
    },
    /// Inject a frame on a connection.
    Inject {
        /// Connection index.
        conn: u8,
        /// Direction.
        to_r: bool,
        /// Frame.
        frame: FrameSel,
    },
    /// The network kills a connection.
    Kill {
        /// Connection index.
        conn: u8,
    },
    /// The user cancels an initiator attempt.
    CancelInitiator {
        /// Connection index.
        conn: u8,
    },
    /// Make the peer stores fail (or work).
    StoreFails(bool),
}

/// Deterministic secrets: secret `n` is `[n; 16]`, code `n` is `n` in 8 digits (n from 1).
#[derive(Debug, Default)]
pub struct CountingSecrets(pub u8);

impl SecretSource for CountingSecrets {
    fn secret(&mut self) -> PairingSecret {
        self.0 = self.0.wrapping_add(1);
        PairingSecret::from_bytes(&[self.0; 16]).expect("16 bytes")
    }
    fn code(&mut self) -> PairingCode {
        self.0 = self.0.wrapping_add(1);
        code_of(self.0)
    }
}

fn code_of(n: u8) -> PairingCode {
    PairingCode::parse(&format!("{n:08}")).expect("8 digits")
}

/// What R showed.
#[derive(Debug, Clone)]
enum Shown {
    Link(String),
    Code(PairingCode),
}

/// The PAKE messages of one connection: as made by one side, and as the other got them.
#[derive(Debug, Default)]
struct Pake {
    i_code: Option<PairingCode>,
    share_i: Option<Vec<u8>>,
    share_i_at_r: Option<Vec<u8>>,
    share_r: Option<Vec<u8>>,
    share_r_at_i: Option<Vec<u8>>,
    confirm: Option<Vec<u8>>,
    confirm_at_r: Option<Vec<u8>>,
}

#[derive(Debug)]
enum Origin {
    /// Made by R for this connection.
    R,
    /// Made by this connection's initiator machine.
    I,
    Injected,
}

#[derive(Debug)]
struct SimConn {
    client: u8,
    e_i: ChannelBinding,
    e_r: ChannelBinding,
    initiator: Option<Initiator>,
    to_r: VecDeque<(PairEnvelope, Origin)>,
    to_i: VecDeque<(PairEnvelope, Origin)>,
    r_open: bool,
    i_open: bool,
    /// A request with a valid MAC for this secret (index) reached R.
    valid_request: Option<u8>,
    r_sent_accept: bool,
    r_got_complete_after_accept: bool,
    /// The last PairAccept delivered to I was genuine.
    i_genuine_accept: bool,
    i_stored: bool,
    r_stored: bool,
    pake: Pake,
}

/// The simulation state.
#[derive(Debug)]
pub struct Sim {
    now: u64,
    policy: PairingPolicy,
    r: Responder<CountingSecrets>,
    r_local: LocalInfo,
    clients: Vec<(Identity, LocalInfo)>,
    /// What every window showed, by secret index.
    shown: BTreeMap<u8, Shown>,
    /// Wrong codes in this window, and whether R still has to act on the last one.
    wrong_codes: u32,
    wrong_code_open: bool,
    /// When codes were locked out, unless something was paired since.
    locked_at: Option<u64>,
    recorded_shares: Vec<Vec<u8>>,
    current_secret: Option<u8>,
    secret_counter: u8,
    conns: BTreeMap<ConnId, SimConn>,
    next_conn: ConnId,
    accepted_secrets: BTreeSet<u8>,
    paired_windows: BTreeSet<u64>,
    recorded_macs: Vec<Vec<u8>>,
    store_fails: bool,
}

fn local(id: &Identity, n: u8) -> LocalInfo {
    LocalInfo {
        pk: id.public_key(),
        name: format!("dev{n}"),
        kind: DeviceKind::Desktop,
        disc_key: DiscKey::from_bytes(&[n; 32]).expect("32"),
    }
}

fn binding(conn: ConnId, side: u8) -> ChannelBinding {
    let mut b = [0u8; 32];
    b[..8].copy_from_slice(&conn.to_le_bytes());
    b[8] = side;
    ChannelBinding::from_bytes(b)
}

fn r_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 50000)
}

fn client_addr(c: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20 + c)), 50001)
}

impl Sim {
    /// A fresh simulation with `policy`.
    pub fn new(policy: PairingPolicy) -> Self {
        // Fixed identities keep the scenarios deterministic.
        let r_id = Identity::from_secret_bytes(&[0x52; 32]).expect("seed");
        let r_local = local(&r_id, 0xEE);
        let clients = (0..CLIENTS)
            .map(|c| {
                let id = Identity::from_secret_bytes(&[0x30 + c; 32]).expect("seed");
                let l = local(&id, c);
                (id, l)
            })
            .collect();
        Self {
            now: 0,
            policy,
            r: Responder::new(r_local.clone(), policy, CountingSecrets::default()),
            r_local,
            clients,
            shown: BTreeMap::new(),
            wrong_codes: 0,
            wrong_code_open: false,
            locked_at: None,
            recorded_shares: Vec::new(),
            current_secret: None,
            secret_counter: 0,
            conns: BTreeMap::new(),
            next_conn: 0,
            accepted_secrets: BTreeSet::new(),
            paired_windows: BTreeSet::new(),
            recorded_macs: Vec::new(),
            store_fails: false,
        }
    }

    fn show(&mut self, s: Shown) {
        self.secret_counter = self.secret_counter.wrapping_add(1);
        self.current_secret = Some(self.secret_counter);
        self.shown.insert(self.secret_counter, s);
    }

    /// The code R shows now, if it shows one.
    fn current_code(&self) -> Option<PairingCode> {
        match self.shown.get(&self.current_secret?) {
            Some(Shown::Code(c)) => Some(c.clone()),
            _ => None,
        }
    }

    fn secret_of(idx: u8) -> PairingSecret {
        PairingSecret::from_bytes(&[idx; 16]).expect("16")
    }

    fn conn_at(&self, i: u8) -> Option<ConnId> {
        if self.conns.is_empty() {
            return None;
        }
        self.conns
            .keys()
            .nth(usize::from(i) % self.conns.len())
            .copied()
    }

    /// Run one step.
    pub fn step(&mut self, s: &Step) {
        match s {
            Step::Open => {
                if let Ok(w) = self.r.open(self.now, &[r_addr()]) {
                    self.show(Shown::Link(w.uri.expose().to_owned()));
                    self.wrong_codes = 0;
                }
            }
            Step::OpenCode => {
                let must_wait = self
                    .locked_at
                    .is_some_and(|t| self.now < t + self.policy.lockout_base_ms);
                match self.r.open_code(self.now) {
                    Ok(w) => {
                        assert!(!must_wait, "a code window opened during the lockout");
                        self.show(Shown::Code(w.code));
                        self.wrong_codes = 0;
                    }
                    Err(OpenError::LockedOut { .. }) => {
                        assert!(self.locked_at.is_some(), "locked out without wrong codes");
                    }
                    Err(e) => panic!("{e}"),
                }
            }
            Step::Cancel => self.r.cancel(self.now),
            Step::Advance(t) => {
                self.now += u64::from(*t) * 64;
                self.r.tick(self.now);
                let ids: Vec<ConnId> = self.conns.keys().copied().collect();
                for id in ids {
                    if let Some(i) = self.conns.get_mut(&id).and_then(|c| c.initiator.as_mut()) {
                        i.tick(self.now);
                    }
                    self.pump_i(id);
                }
            }
            Step::Connect { client, spliced } => self.connect(*client % CLIENTS, *spliced),
            Step::Deliver { conn, to_r } => {
                if let Some(id) = self.conn_at(*conn) {
                    self.deliver(id, *to_r);
                }
            }
            Step::Flush { conn } => {
                if let Some(id) = self.conn_at(*conn) {
                    for _ in 0..16 {
                        let Some(c) = self.conns.get(&id) else { break };
                        if c.to_r.is_empty() && c.to_i.is_empty() {
                            break;
                        }
                        self.deliver(id, true);
                        self.pump_r();
                        self.deliver(id, false);
                        self.pump_r();
                    }
                }
            }
            Step::Drop { conn, to_r } => {
                if let Some(id) = self.conn_at(*conn)
                    && let Some(c) = self.conns.get_mut(&id)
                {
                    if *to_r {
                        c.to_r.pop_front();
                    } else {
                        c.to_i.pop_front();
                    }
                }
            }
            Step::Inject { conn, to_r, frame } => {
                if let Some(id) = self.conn_at(*conn) {
                    let msg = self.make_frame(id, *to_r, frame);
                    if let Some(c) = self.conns.get_mut(&id) {
                        if *to_r {
                            c.to_r.push_back((msg, Origin::Injected));
                        } else {
                            c.to_i.push_back((msg, Origin::Injected));
                        }
                    }
                }
            }
            Step::Kill { conn } => {
                if let Some(id) = self.conn_at(*conn) {
                    self.kill(id);
                }
            }
            Step::CancelInitiator { conn } => {
                if let Some(id) = self.conn_at(*conn) {
                    if let Some(i) = self.conns.get_mut(&id).and_then(|c| c.initiator.as_mut()) {
                        i.cancel(self.now);
                    }
                    self.pump_i(id);
                }
            }
            Step::StoreFails(f) => self.store_fails = *f,
        }
        self.pump_r();
        self.check_global();
    }

    fn make_frame(&self, id: ConnId, to_r: bool, f: &FrameSel) -> PairEnvelope {
        let c = &self.conns[&id];
        let pk_i = self.clients[usize::from(c.client)].1.pk;
        let mac = |sel: &MacSel, role_i: bool| -> Vec<u8> {
            match sel {
                MacSel::Random(b) => vec![*b; 32],
                MacSel::Short => vec![0; 31],
                MacSel::WrongSecret => {
                    // Not R's secret and not the one in client 2's forged URI either.
                    let s = PairingSecret::from_bytes(&[0xF1; 16]).expect("16");
                    let e = if to_r { &c.e_r } else { &c.e_i };
                    let t = PairingTranscript {
                        secret: &s,
                        binding: e,
                        pk_r: &self.r_local.pk,
                        pk_i: &pk_i,
                    };
                    if role_i {
                        t.mac_i().as_bytes().to_vec()
                    } else {
                        t.mac_r().as_bytes().to_vec()
                    }
                }
                MacSel::Replay => self
                    .recorded_macs
                    .last()
                    .cloned()
                    .unwrap_or_else(|| vec![7; 32]),
            }
        };
        let share = |sel: &ShareSel| -> Vec<u8> {
            match sel {
                ShareSel::Random(b) => vec![*b; 32],
                ShareSel::Short => vec![0; 31],
                ShareSel::Attacker => {
                    let e = if to_r { &c.e_r } else { &c.e_i };
                    let guess = code_of(0);
                    CodeInitiator::start(&guess, e, &self.r_local.pk, &pk_i)
                        .share()
                        .to_vec()
                }
                ShareSel::Replay => self
                    .recorded_shares
                    .last()
                    .cloned()
                    .unwrap_or_else(|| vec![7; 32]),
            }
        };
        let body = match f {
            FrameSel::CodeRequest { v, share: s } => pair_envelope::Body::Req(PairRequest {
                v: *v % 4,
                share: share(s),
                ..Default::default()
            }),
            FrameSel::Share(s) => pair_envelope::Body::Share(PairShare { share: share(s) }),
            FrameSel::Confirm(m) => pair_envelope::Body::Confirm(PairConfirm { mac: mac(m, true) }),
            FrameSel::CodeComplete(n) => pair_envelope::Body::Done(PairComplete {
                name: "fake".into(),
                kind: 1,
                disc_key: vec![9; 31 + usize::from(*n % 3)],
            }),
            FrameSel::Request {
                v,
                mac: m,
                name_len,
                disc_len,
            } => pair_envelope::Body::Req(PairRequest {
                v: *v % 4,
                mac: mac(m, true),
                name: "x".repeat(usize::from(*name_len % 81)),
                kind: 1,
                disc_key: vec![9; 31 + usize::from(*disc_len % 3)],
                ..Default::default()
            }),
            FrameSel::Accept { mac: m, disc_len } => pair_envelope::Body::Acc(PairAccept {
                mac: mac(m, false),
                name: "fake".into(),
                kind: 3,
                disc_key: vec![9; 31 + usize::from(*disc_len % 3)],
            }),
            FrameSel::Complete => pair_envelope::Body::Done(PairComplete::default()),
            FrameSel::Reject(r) => pair_envelope::Body::Rej(PairReject { reason: *r }),
            FrameSel::Empty => return PairEnvelope { body: None },
        };
        PairEnvelope { body: Some(body) }
    }

    fn connect(&mut self, client: u8, spliced: bool) {
        let shown = match client {
            0 | 1 => self
                .current_secret
                .and_then(|s| self.shown.get(&s).cloned()),
            2 => self.shown.values().last().map(|s| match s {
                Shown::Link(u) => {
                    // Same pk and address, wrong secret.
                    let p = nibble_crypto::PairingUri::parse(u).expect("own uri parses");
                    let forged = nibble_crypto::PairingUri {
                        secret: PairingSecret::from_bytes(&[0xF0; 16]).expect("16"),
                        ..p
                    };
                    Shown::Link(forged.to_uri().to_string())
                }
                Shown::Code(_) => Shown::Code(PairingCode::parse("99999999").expect("8 digits")),
            }),
            _ => self.shown.values().next().cloned(),
        };
        let local = self.clients[usize::from(client)].1.clone();
        let mut pake = Pake::default();
        let initiator = shown.and_then(|s| match s {
            Shown::Link(u) => Initiator::start(self.now, &u, local.clone(), self.policy).ok(),
            Shown::Code(code) => {
                pake.i_code = Some(code.clone());
                Some(Initiator::start_code(
                    self.now,
                    code,
                    vec![r_addr()],
                    local.clone(),
                    self.policy,
                ))
            }
        });
        self.next_conn += 1;
        let id = self.next_conn;
        let e_i = binding(id, 1);
        let e_r = if spliced {
            binding(id, 2)
        } else {
            binding(id, 1)
        };
        let mut c = SimConn {
            client,
            e_i: e_i.clone(),
            e_r: e_r.clone(),
            initiator,
            to_r: VecDeque::new(),
            to_i: VecDeque::new(),
            r_open: true,
            i_open: true,
            valid_request: None,
            r_sent_accept: false,
            r_got_complete_after_accept: false,
            i_genuine_accept: false,
            i_stored: false,
            r_stored: false,
            pake,
        };
        // The transport refuses the handshake when no window is open.
        let window_open = self.r.window().is_some();
        if let Some(i) = c.initiator.as_mut() {
            // Consume the Dial output.
            while let Some(o) = i.poll_output() {
                assert!(
                    matches!(o, InitiatorOutput::Dial { .. }),
                    "first output is Dial"
                );
            }
            if window_open {
                i.dialed(self.now, self.r_local.pk, e_i, r_addr());
            } else {
                i.dial_failed(self.now, PairDialError::Failed);
            }
        }
        if !window_open {
            c.r_open = false;
        }
        self.conns.insert(id, c);
        if window_open {
            self.r
                .connection(self.now, id, local.pk, e_r, client_addr(client), true);
        }
        self.pump_i(id);
    }

    fn deliver(&mut self, id: ConnId, to_r: bool) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if to_r {
            let Some((msg, _)) = c.to_r.pop_front() else {
                return;
            };
            if !c.r_open {
                return;
            }
            self.r_receive(id, msg);
        } else {
            let Some((msg, origin)) = c.to_i.pop_front() else {
                return;
            };
            if !c.i_open {
                return;
            }
            self.i_receive(id, msg, &origin);
        }
    }

    /// I receives `msg` on `id` (and its outputs run), with the bookkeeping for the invariants.
    fn i_receive(&mut self, id: ConnId, msg: PairEnvelope, origin: &Origin) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if let Some(pair_envelope::Body::Acc(a)) = &msg.body {
            self.recorded_macs.push(a.mac.clone());
            c.i_genuine_accept = matches!(origin, Origin::R) && c.e_i == c.e_r;
        }
        if let Some(pair_envelope::Body::Share(m)) = &msg.body {
            self.recorded_shares.push(m.share.clone());
            c.pake.share_r_at_i.get_or_insert(m.share.clone());
        }
        if let Some(i) = c.initiator.as_mut() {
            i.frame(self.now, msg);
        }
        self.pump_i(id);
    }

    /// R receives `msg` on `id`, with the bookkeeping for the invariants.
    fn r_receive(&mut self, id: ConnId, msg: PairEnvelope) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        match &msg.body {
            Some(pair_envelope::Body::Req(req)) => {
                self.recorded_macs.push(req.mac.clone());
                self.recorded_shares.push(req.share.clone());
                c.pake.share_i_at_r.get_or_insert(req.share.clone());
                if let Some(cur) = self.current_secret {
                    let s = Self::secret_of(cur);
                    let pk_i = self.clients[usize::from(c.client)].1.pk;
                    let ok = PairingTranscript {
                        secret: &s,
                        binding: &c.e_r,
                        pk_r: &self.r_local.pk,
                        pk_i: &pk_i,
                    }
                    .verify_mac_i(&req.mac);
                    if ok && req.v == 1 {
                        c.valid_request = Some(cur);
                    }
                }
            }
            Some(pair_envelope::Body::Confirm(m)) => {
                self.recorded_macs.push(m.mac.clone());
                c.pake.confirm_at_r.get_or_insert(m.mac.clone());
            }
            Some(pair_envelope::Body::Done(_)) if c.r_sent_accept => {
                c.r_got_complete_after_accept = true;
            }
            _ => {}
        }
        self.r.frame(self.now, id, msg);
    }

    fn kill(&mut self, id: ConnId) {
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        let (r_open, i_open) = (c.r_open, c.i_open);
        c.r_open = false;
        c.i_open = false;
        c.to_r.clear();
        c.to_i.clear();
        if let Some(i) = c.initiator.as_mut()
            && i_open
        {
            i.closed(self.now, None);
        }
        if r_open {
            self.r.closed(self.now, id);
        }
        self.pump_i(id);
    }

    /// Run the initiator's outputs.
    fn pump_i(&mut self, id: ConnId) {
        loop {
            let Some(c) = self.conns.get_mut(&id) else {
                return;
            };
            let Some(i) = c.initiator.as_mut() else {
                return;
            };
            let Some(o) = i.poll_output() else { return };
            match o {
                InitiatorOutput::Dial { .. } => panic!("Dial only first"),
                InitiatorOutput::Send(msg) => {
                    match &msg.body {
                        Some(pair_envelope::Body::Req(r)) if r.v == 2 => {
                            assert!(
                                r.name.is_empty() && r.disc_key.is_empty() && r.mac.is_empty(),
                                "I says who it is before R's proof"
                            );
                            assert!(c.pake.share_i.replace(r.share.clone()).is_none());
                        }
                        Some(pair_envelope::Body::Confirm(m)) => {
                            assert!(
                                c.pake.confirm.replace(m.mac.clone()).is_none(),
                                "I guesses once"
                            );
                        }
                        Some(pair_envelope::Body::Done(_)) => {
                            assert!(c.i_stored, "PairComplete only after storing R");
                        }
                        _ => {}
                    }
                    if c.i_open {
                        c.to_r.push_back((msg, Origin::I));
                    }
                }
                InitiatorOutput::Close { linger, .. } => {
                    let was_open = c.i_open;
                    c.i_open = false;
                    if !linger {
                        c.to_r.clear();
                    }
                    // Lingering: frames already queued may still arrive; then R sees the close.
                    let flush: Vec<_> = c.to_r.drain(..).collect();
                    let r_open = c.r_open;
                    c.r_open = false;
                    if was_open && r_open {
                        for (m, _) in flush {
                            self.r_receive(id, m);
                            self.pump_r();
                        }
                        self.r.closed(self.now, id);
                        self.pump_r();
                    }
                }
                InitiatorOutput::Store(peer) => {
                    assert!(
                        c.i_genuine_accept,
                        "I stored R without a genuine PairAccept"
                    );
                    assert_eq!(peer.pk, self.r_local.pk, "I stored another key than pk_R");
                    assert!(peer.unconfirmed, "I stores R as unconfirmed");
                    c.i_stored = true;
                    let ok = !self.store_fails;
                    i.stored(self.now, ok);
                }
                InitiatorOutput::Event(_) => {}
            }
        }
    }

    /// Run R's outputs.
    fn pump_r(&mut self) {
        while let Some(o) = self.r.poll_output() {
            let code = self.current_code();
            match o {
                ResponderOutput::Send { conn, msg } => {
                    let c = self
                        .conns
                        .get_mut(&conn)
                        .expect("R sends only on known connections");
                    match &msg.body {
                        Some(pair_envelope::Body::Acc(_)) => {
                            let secret = if let Some(code) = code {
                                let p = &c.pake;
                                assert_eq!(p.i_code, Some(code), "I has the current code");
                                assert!(c.e_i == c.e_r, "the same connection");
                                assert!(p.share_i.is_some() && p.share_i == p.share_i_at_r);
                                assert!(p.share_r.is_some() && p.share_r == p.share_r_at_i);
                                assert!(p.confirm.is_some() && p.confirm == p.confirm_at_r);
                                self.current_secret.expect("a code is shown")
                            } else {
                                c.valid_request
                                    .expect("PairAccept only after a valid mac_I")
                            };
                            assert_eq!(
                                Some(secret),
                                self.current_secret,
                                "PairAccept only for the current secret"
                            );
                            assert!(!c.r_sent_accept, "one PairAccept per connection");
                            assert!(
                                self.accepted_secrets.insert(secret),
                                "a secret is accepted at most once"
                            );
                            c.r_sent_accept = true;
                        }
                        Some(pair_envelope::Body::Share(m)) => {
                            assert!(code.is_some(), "a share only in a code window");
                            assert!(
                                c.pake.share_r.replace(m.share.clone()).is_none(),
                                "one share per connection"
                            );
                        }
                        Some(pair_envelope::Body::Rej(r)) => {
                            let reason = PairRejectReason::try_from(r.reason).ok();
                            if code.is_some() && reason == Some(PairRejectReason::AuthFailed) {
                                assert!(c.pake.share_r.is_some() && c.pake.confirm_at_r.is_some());
                                assert!(!self.wrong_code_open);
                                self.wrong_code_open = true;
                                self.wrong_codes += 1;
                            }
                            if !c.r_sent_accept {
                                assert!(
                                    matches!(
                                        reason,
                                        Some(
                                            PairRejectReason::AuthFailed
                                                | PairRejectReason::BadRequest
                                                | PairRejectReason::UnsupportedVersion
                                        )
                                    ),
                                    "nothing specific before the MAC check"
                                );
                            }
                        }
                        _ => panic!("R sends only PairShare, PairAccept or PairReject"),
                    }
                    if c.r_open {
                        c.to_i.push_back((msg, Origin::R));
                    }
                }
                ResponderOutput::Close { conn, how, linger } => {
                    let c = self
                        .conns
                        .get_mut(&conn)
                        .expect("R closes only known connections");
                    if how == PairClose::Paired {
                        assert!(c.r_stored, "PAIRED only after storing");
                    }
                    let was_open = c.r_open;
                    c.r_open = false;
                    if !linger {
                        c.to_i.clear();
                    }
                    let flush: Vec<_> = c.to_i.drain(..).collect();
                    let i_open = c.i_open;
                    if was_open && i_open {
                        for (m, origin) in flush {
                            self.i_receive(conn, m, &origin);
                        }
                        let code = match how {
                            PairClose::Paired => CloseCode::Paired,
                            PairClose::Failed => CloseCode::PairingFailed,
                            PairClose::NoError => CloseCode::NoError,
                        };
                        if let Some(c) = self.conns.get_mut(&conn) {
                            c.i_open = false;
                            if let Some(i) = c.initiator.as_mut() {
                                i.closed(self.now, Some(code));
                            }
                        }
                    } else if let Some(c) = self.conns.get_mut(&conn) {
                        c.i_open = false;
                    }
                    self.pump_i(conn);
                }
                ResponderOutput::Store { conn, peer } => {
                    let c = self.conns.get_mut(&conn).expect("known connection");
                    assert!(c.r_sent_accept, "R stores only after PairAccept");
                    assert!(
                        c.r_got_complete_after_accept,
                        "R stores only after PairComplete"
                    );
                    assert_eq!(
                        peer.pk,
                        self.clients[usize::from(c.client)].1.pk,
                        "R stores the TLS key"
                    );
                    assert!(!peer.unconfirmed);
                    assert!(!c.r_stored, "stored once");
                    c.r_stored = true;
                    let ok = !self.store_fails;
                    if !ok {
                        c.r_stored = false;
                    }
                    self.r.stored(self.now, conn, ok);
                }
                ResponderOutput::StopOffering { .. } => {}
                ResponderOutput::Event(ResponderEvent::Paired { window, .. }) => {
                    assert!(
                        self.paired_windows.insert(window),
                        "at most one success per window"
                    );
                    self.locked_at = None;
                }
                ResponderOutput::Event(ResponderEvent::NewCode { code: new, .. }) => {
                    assert!(self.wrong_code_open, "only a wrong code replaces the code");
                    self.wrong_code_open = false;
                    assert!(self.wrong_codes < self.policy.max_failures);
                    assert_ne!(code, Some(new.clone()));
                    self.show(Shown::Code(new));
                }
                ResponderOutput::Event(ResponderEvent::WindowClosed { reason, .. }) => {
                    assert_eq!(
                        reason == WindowEnd::Failures,
                        self.wrong_code_open,
                        "a window closes for wrong codes at the third, and only then"
                    );
                    if reason == WindowEnd::Failures {
                        assert_eq!(self.wrong_codes, self.policy.max_failures);
                        self.wrong_code_open = false;
                        self.locked_at = Some(self.now);
                    }
                }
                ResponderOutput::Event(_) => {}
            }
        }
    }

    fn check_global(&self) {
        assert!(!self.wrong_code_open, "a wrong code was not counted");
        assert!(
            self.r.connections() <= self.policy.max_connections,
            "R tracks at most max_connections"
        );
    }

    /// Successful pairings seen so far: (R stored, I stored) per connection.
    pub fn outcomes(&self) -> Vec<(bool, bool)> {
        self.conns
            .values()
            .map(|c| (c.r_stored, c.i_stored))
            .collect()
    }
}

/// Run a scenario; panics on an invariant violation.
pub fn run(policy: PairingPolicy, steps: &[Step]) -> Sim {
    let mut sim = Sim::new(policy);
    for s in steps.iter().take(MAX_STEPS) {
        sim.step(s);
    }
    sim
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! proptest model: a 3-node full mesh of engines over in-memory direct links.
//!
//! Each unordered pair of nodes has a link that goes up and down at random. A link carries two
//! FIFO queues (one per direction: in-order delivery within a link, like a QUIC stream);
//! which queue delivers next is random (random delays across links). Copies happen on random
//! nodes; every clipboard write is fed back to the writer as a local change (the echo a real
//! backend reports), half of the time without the own-write marker.
//!
//! Invariants checked on every step:
//! - **own origin only**: every offer a node sends is for an item it created, and it is its
//!   latest own item (so received items are never re-offered: no loops, no forwarding);
//! - **direct only**: every written item came over the link from its origin;
//! - **no echoes**: a node never writes its own item, and a write fed back never creates an item;
//! - **no duplicates**: a node never writes the same item twice, and the bytes written are the
//!   origin's bytes;
//!
//! and at the end, after all links are up and all queues drained: **convergence**: every node's
//! current item is at least as new (LWW) as every node's latest own item that is still eligible
//! for the offline queue (≤ 10 min old); if all are eligible, all nodes hold the LWW winner.

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use common::blake3_hash;
use nibble_proto::v1::{ClipAck, ClipOffer, ClipRequest};
use nibble_proto::validate::EffectiveLimits;
use nibble_sync::engine::{Event, LocalClip, Output};
use nibble_sync::policy::LATEST_ITEM_MAX_AGE_MS;
use nibble_sync::{
    ClipItemId, Config, DeviceId, Engine, PersistentState, SessionCaps, Stamp, Time,
};
use proptest::prelude::*;

type Hasher = fn(&str, &[u8]) -> [u8; 32];

const N: usize = 3;
const BASE_WALL: u64 = 1_765_000_000_000;
/// Per-node wall-clock skew, well inside the 60 s drift bound.
const SKEW_MS: [i64; N] = [0, 4_000, -3_000];
/// Every 16th copy is larger than the default 16 KiB inline limit, so it is pulled.
const LARGE: usize = 16 * 1024 + 100;

#[derive(Debug, Clone)]
enum Msg {
    Offer(ClipOffer),
    Ack(ClipAck),
    Request(ClipRequest),
    /// A `CLIP_PAYLOAD` stream, or `None` for `Error{NOT_AVAILABLE}` in reply to a request.
    Payload {
        transfer_id: u64,
        data: Option<Vec<u8>>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Action {
    /// A user copy on `node`; `kind` picks unique, shared or large content.
    Copy { node: u8, kind: u8 },
    /// Deliver the head of the `pick`-th non-empty queue.
    Deliver { pick: u8 },
    /// Time passes.
    Advance { ms: u16 },
    /// A node's timer fires.
    Tick { node: u8 },
    /// Link `pair` (0: 0–1, 1: 0–2, 2: 1–2) goes down or up.
    Toggle { pair: u8 },
}

fn pair_nodes(pair: usize) -> (usize, usize) {
    [(0, 1), (0, 2), (1, 2)][pair]
}

fn pair_of(a: usize, b: usize) -> usize {
    match (a.min(b), a.max(b)) {
        (0, 1) => 0,
        (0, 2) => 1,
        _ => 2,
    }
}

fn node_id(n: usize) -> DeviceId {
    DeviceId([n as u8 + 1; 16])
}

fn index_of(id: DeviceId) -> usize {
    usize::from(id.0[0]) - 1
}

struct Sim {
    engines: Vec<Engine<Hasher>>,
    now: u64,
    up: [bool; 3],
    /// `queues[from][to]`.
    queues: [[VecDeque<Msg>; N]; N],
    /// Items each node created, with their bytes.
    created: Vec<BTreeMap<ClipItemId, Vec<u8>>>,
    written: Vec<BTreeSet<ClipItemId>>,
    /// Model time of each node's latest item creation (for the 10-minute rule).
    copy_time: [u64; N],
    seq: u64,
    copies: usize,
    writes: usize,
    offers: usize,
}

impl Sim {
    fn new() -> Self {
        let engines = (0..N)
            .map(|n| {
                Engine::new(
                    Config::new(node_id(n)),
                    blake3_hash as Hasher,
                    PersistentState::default(),
                )
            })
            .collect();
        let mut sim = Self {
            engines,
            now: 0,
            up: [false; 3],
            queues: Default::default(),
            created: vec![BTreeMap::new(); N],
            written: vec![BTreeSet::new(); N],
            copy_time: [0; N],
            seq: 0,
            copies: 0,
            writes: 0,
            offers: 0,
        };
        for pair in 0..3 {
            sim.set_link(pair, true);
        }
        sim
    }

    fn time(&self, n: usize) -> Time {
        Time {
            wall_ms: BASE_WALL
                .checked_add_signed(SKEW_MS[n])
                .unwrap()
                .saturating_add(self.now),
            mono_ms: self.now,
        }
    }

    fn set_link(&mut self, pair: usize, up: bool) {
        if self.up[pair] == up {
            return;
        }
        self.up[pair] = up;
        let (a, b) = pair_nodes(pair);
        if up {
            let caps = SessionCaps {
                send: true,
                recv: true,
                peer_accepts_sensitive: false,
                pull: true,
                image: Default::default(),
            };
            for (x, y) in [(a, b), (b, a)] {
                let t = self.time(x);
                let out =
                    self.engines[x].peer_connected(node_id(y), caps, EffectiveLimits::default(), t);
                self.handle(x, out, None);
            }
        } else {
            self.queues[a][b].clear();
            self.queues[b][a].clear();
            for (x, y) in [(a, b), (b, a)] {
                let out = self.engines[x].peer_disconnected(&node_id(y));
                self.handle(x, out, None);
            }
        }
    }

    fn send(&mut self, from: usize, to: DeviceId, msg: Msg) {
        let to = index_of(to);
        assert_ne!(from, to);
        if self.up[pair_of(from, to)] {
            self.queues[from][to].push_back(msg);
        }
    }

    /// Execute a node's outputs. `request` is the transfer id of the `ClipRequest` that caused
    /// them, so an `Error{NOT_AVAILABLE}` reaches the requester as a failed pull.
    fn handle(&mut self, n: usize, out: Vec<Output>, request: Option<(DeviceId, u64)>) {
        for o in out {
            match o {
                Output::Persist(_) | Output::CancelPull { .. } | Output::ClearClipboard { .. } => {}
                Output::SendOffer { peer, offer } => {
                    let id = ClipItemId::from_wire(offer.id.as_ref()).unwrap();
                    assert_eq!(id.origin, node_id(n), "node {n} offered a foreign item");
                    assert!(
                        self.created[n].contains_key(&id),
                        "offered an item it never created"
                    );
                    assert_eq!(
                        self.engines[n].latest_own().map(|o| o.id()),
                        Some(id),
                        "only the latest own item is offered"
                    );
                    self.offers += 1;
                    self.send(n, peer, Msg::Offer(offer));
                }
                Output::SendAck { peer, ack } => self.send(n, peer, Msg::Ack(ack)),
                Output::SendRequest { peer, request } => {
                    self.send(n, peer, Msg::Request(request));
                }
                Output::ServePull {
                    peer,
                    transfer_id,
                    id,
                    data,
                } => {
                    assert_eq!(id.origin, node_id(n), "served a foreign item");
                    let data = Some(data.as_bytes().to_vec());
                    self.send(n, peer, Msg::Payload { transfer_id, data });
                }
                Output::SendError { peer, code } => {
                    let (rp, transfer_id) = request.expect("errors only answer requests here");
                    assert_eq!(rp, peer);
                    assert_eq!(code, nibble_proto::v1::ErrorCode::NotAvailable);
                    self.send(
                        n,
                        peer,
                        Msg::Payload {
                            transfer_id,
                            data: None,
                        },
                    );
                }
                Output::WriteClipboard(item) => {
                    assert_ne!(
                        item.id.origin,
                        node_id(n),
                        "echo: node {n} wrote its own item"
                    );
                    assert!(
                        self.written[n].insert(item.id),
                        "node {n} wrote {:?} twice",
                        item.id
                    );
                    let origin = index_of(item.id.origin);
                    assert_eq!(
                        self.created[origin].get(&item.id).map(Vec::as_slice),
                        Some(item.data.as_bytes()),
                        "written bytes differ from the origin's"
                    );
                    self.writes += 1;
                    // The backend reports our own write as a clipboard change.
                    let echo = LocalClip {
                        own_write: self.seq.is_multiple_of(2),
                        ..LocalClip::text(item.data.as_bytes().to_vec())
                    };
                    let t = self.time(n);
                    let out = self.engines[n].local_clip(echo, t);
                    assert!(
                        !out.iter()
                            .any(|o| matches!(o, Output::Event(Event::LocalItemCreated { .. }))),
                        "echo became a new item"
                    );
                    self.handle(n, out, None);
                }
                Output::Event(_) | Output::HeldChanged => {}
            }
        }
    }

    fn copy(&mut self, n: usize, kind: u8) {
        self.seq += 1;
        let data = match kind % 16 {
            0 => {
                let mut d = format!("large {n} {}", self.seq).into_bytes();
                d.resize(LARGE, b'.');
                d
            }
            1 | 2 => format!("shared {}", kind % 4).into_bytes(),
            _ => format!("copy {n} {}", self.seq).into_bytes(),
        };
        self.copies += 1;
        let t = self.time(n);
        let out = self.engines[n].local_clip(LocalClip::text(data.clone()), t);
        for o in &out {
            if let Output::Event(Event::LocalItemCreated { id, .. }) = o {
                assert_eq!(id.origin, node_id(n));
                self.created[n].insert(*id, data.clone());
                self.copy_time[n] = self.now;
            }
        }
        self.handle(n, out, None);
    }

    fn deliver(&mut self, pick: usize) -> bool {
        let links: Vec<(usize, usize)> = (0..N)
            .flat_map(|a| (0..N).map(move |b| (a, b)))
            .filter(|&(a, b)| !self.queues[a][b].is_empty())
            .collect();
        if links.is_empty() {
            return false;
        }
        let (from, to) = links[pick % links.len()];
        let msg = self.queues[from][to].pop_front().unwrap();
        let t = self.time(to);
        let sender = node_id(from);
        let e = &mut self.engines[to];
        match msg {
            Msg::Offer(o) => {
                let out = e.on_offer(sender, &o, t);
                self.handle(to, out, None);
            }
            Msg::Ack(a) => {
                let out = e.on_ack(sender, &a, t);
                self.handle(to, out, None);
            }
            Msg::Request(r) => {
                let out = e.on_request(sender, &r, t);
                self.handle(to, out, Some((sender, r.transfer_id)));
            }
            Msg::Payload { transfer_id, data } => {
                let out = e.on_pull_result(sender, transfer_id, data, t);
                self.handle(to, out, None);
            }
        }
        true
    }

    fn tick(&mut self, n: usize) {
        let t = self.time(n);
        let out = self.engines[n].tick(t);
        self.handle(n, out, None);
    }

    fn apply(&mut self, a: Action) {
        match a {
            Action::Copy { node, kind } => self.copy(usize::from(node) % N, kind),
            Action::Deliver { pick } => {
                self.deliver(usize::from(pick));
            }
            Action::Advance { ms } => self.now += u64::from(ms),
            Action::Tick { node } => self.tick(usize::from(node) % N),
            Action::Toggle { pair } => {
                let pair = usize::from(pair) % 3;
                let up = !self.up[pair];
                self.set_link(pair, up);
            }
        }
    }

    /// All links up, then deliver and tick until nothing moves.
    fn settle(&mut self) {
        for pair in 0..3 {
            self.set_link(pair, true);
        }
        for _ in 0..200 {
            let mut moved = false;
            while self.deliver(0) {
                moved = true;
            }
            self.now += 600; // lets rate-limited offers and retries go out
            for n in 0..N {
                self.tick(n);
            }
            if !moved && self.queues.iter().flatten().all(VecDeque::is_empty) {
                return;
            }
        }
        panic!("the mesh did not settle");
    }

    fn check_convergence(&self) {
        let eligible: Vec<Stamp> = (0..N)
            .filter_map(|m| {
                let own = self.engines[m].latest_own()?;
                assert!(self.created[m].contains_key(&own.id()));
                (self.age_of(m) <= LATEST_ITEM_MAX_AGE_MS).then_some(Stamp {
                    hlc: own.hlc(),
                    origin: node_id(m),
                })
            })
            .collect();
        for (n, e) in self.engines.iter().enumerate() {
            let cur = e.current().map(|c| c.stamp);
            for s in &eligible {
                assert!(
                    cur.is_some_and(|c| c >= *s),
                    "node {n} did not converge: current {cur:?} < {s:?}"
                );
            }
        }
        let with_items = self.engines.iter().filter(|e| e.latest_own().is_some());
        if eligible.len() == with_items.count() {
            let first = self.engines[0].current().map(|c| c.id);
            for e in &self.engines[1..] {
                assert_eq!(e.current().map(|c| c.id), first, "nodes disagree");
            }
        }
    }

    /// Age of node `m`'s latest own item, from the model's own record of copy times.
    fn age_of(&self, m: usize) -> u64 {
        self.now - self.copy_time[m]
    }
}

fn run(actions: impl IntoIterator<Item = Action>) -> Sim {
    let mut sim = Sim::new();
    for a in actions {
        sim.apply(a);
    }
    sim.settle();
    sim.check_convergence();
    sim
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        3 => (any::<u8>(), any::<u8>()).prop_map(|(node, kind)| Action::Copy { node, kind }),
        8 => any::<u8>().prop_map(|pick| Action::Deliver { pick }),
        2 => (0u16..2000).prop_map(|ms| Action::Advance { ms }),
        1 => any::<u8>().prop_map(|node| Action::Tick { node }),
        1 => any::<u8>().prop_map(|pair| Action::Toggle { pair }),
    ]
}

/// splitmix64: a tiny deterministic PRNG for the long runs (seeded by proptest).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Random actions until `copies` copies have happened.
fn long_run(seed: u64, copies: usize) -> Sim {
    let mut rng = Rng(seed);
    let mut sim = Sim::new();
    while sim.copies < copies {
        let r = rng.next();
        let b = (r >> 8) as u8;
        let a = match r % 100 {
            0..=19 => Action::Copy {
                node: b,
                kind: (r >> 16) as u8,
            },
            20..=79 => Action::Deliver { pick: b },
            80..=89 => Action::Advance {
                ms: ((r >> 16) % 400) as u16,
            },
            90..=97 => Action::Tick { node: b },
            _ => Action::Toggle { pair: b },
        };
        sim.apply(a);
    }
    sim.settle();
    sim.check_convergence();
    sim
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn mesh_short_runs(actions in prop::collection::vec(action(), 1..300)) {
        run(actions);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2, ..ProptestConfig::default() })]

    /// No loops, echoes or duplicates in 10k randomized copies.
    #[test]
    fn mesh_10k_copies(seed in any::<u64>()) {
        let sim = long_run(seed, 10_000);
        prop_assert!(sim.copies >= 10_000);
        prop_assert!(sim.writes > 1_000, "too few writes: {}", sim.writes);
        prop_assert!(sim.offers > 5_000, "too few offers: {}", sim.offers);
    }
}

/// Heavier variant: `cargo test -p nibble-sync --test mesh -- --ignored`.
#[test]
#[ignore = "slow: 32 runs of 10k copies"]
fn mesh_10k_copies_many_seeds() {
    for seed in 0..32 {
        long_run(seed, 10_000);
    }
}

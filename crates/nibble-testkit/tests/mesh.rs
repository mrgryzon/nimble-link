// SPDX-License-Identifier: GPL-3.0-or-later
//! A 3-peer full mesh without forwarding, driven by random copies on random
//! nodes. The integration half of "no node ever offers an item it did not originate" (the
//! proptest half is `crates/nibble-sync/tests/mesh.rs`).
//!
//! - `random_copies_converge_without_loops_echoes_or_forwarding`: 500 copies, runs in nextest.
//! - `random_copies_10k` (ignored): 10 000 copies. Run it with
//!   `cargo test --release -p nibble-testkit --test mesh -- --ignored --nocapture random_copies_10k`
//!   (`NIBBLE_TESTKIT_SEED=<n>` reruns a seed; the seed is printed).

#![allow(clippy::print_stderr)]

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use nibble_core::{DeviceId, DiagnosticEvent, SubmitResult};
use nibble_testkit::harness::{Net, Peer};

/// xorshift64*: no dependency, reproducible from the printed seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn seed() -> u64 {
    std::env::var("NIBBLE_TESTKIT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_0001)
}

/// Wait until every clipboard holds the same text; returns it.
fn converge(net: &Net, what: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let boards: Vec<Option<String>> = net.peers.iter().map(Peer::clipboard).collect();
        if let Some(first) = boards[0]
            .as_ref()
            .filter(|f| boards.iter().all(|b| b.as_ref() == Some(*f)))
        {
            return first.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no convergence ({what}); clipboards differ: {:?}",
            boards
                .iter()
                .map(|b| b.as_ref().map(String::len))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run(copies: usize, checkpoint_every: usize) {
    let seed = seed();
    eprintln!("mesh test: {copies} copies, seed {seed}");
    let mut rng = Rng(seed);
    let net = Net::full_mesh(3);
    let ids: Vec<DeviceId> = net.peers.iter().map(Peer::id).collect();
    let started = Instant::now();
    let mut submitted = vec![0u64; 3];

    for n in 0..copies {
        let node = rng.below(3) as usize;
        let text = format!("copy {n} on node {node} salt {:016x}", rng.next());
        assert_eq!(
            net.peers[node].copy(&text),
            SubmitResult::Queued,
            "seed {seed}"
        );
        submitted[node] += 1;
        // A random gap, mostly none: bursts on one node and interleaved copies on several.
        match rng.below(8) {
            0 => std::thread::sleep(Duration::from_millis(rng.below(4))),
            1 => std::thread::yield_now(),
            _ => {}
        }
        if (n + 1) % checkpoint_every == 0 {
            converge(&net, &format!("after copy {n}, seed {seed}"));
        }
    }
    converge(&net, &format!("after the random copies, seed {seed}"));

    // The last copy of all, with every node settled: everyone converges to exactly it.
    let last_node = rng.below(3) as usize;
    let last = format!("the last copy, from node {last_node}, seed {seed}");
    assert_eq!(net.peers[last_node].copy(&last), SubmitResult::Queued);
    submitted[last_node] += 1;
    for (k, p) in net
        .peers
        .iter()
        .enumerate()
        .filter(|(k, _)| *k != last_node)
    {
        let w = p.wait_clipboard(&last);
        assert_eq!(w.from, ids[last_node], "node {k}");
    }
    // No echo and no forwarding: nothing is written after convergence.
    let writes: Vec<usize> = net.peers.iter().map(Peer::write_count).collect();
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        writes,
        net.peers.iter().map(Peer::write_count).collect::<Vec<_>>(),
        "writes after convergence (echo or forwarding), seed {seed}"
    );
    for p in &net.peers {
        assert_eq!(p.clipboard().as_deref(), Some(last.as_str()), "{}", p.name);
    }

    for (k, p) in net.peers.iter().enumerate() {
        let me = ids[k];
        let diag = p.core().diagnostics();
        assert_eq!(
            diag.local_items, submitted[k],
            "{}: items created, seed {seed}",
            p.name
        );
        p.observe(|o| {
            // Never an echo of our own item, never an item from a third device, never a
            // duplicate write, and per origin strictly increasing counters (LWW never goes back).
            let mut seen = BTreeSet::new();
            let mut last_counter: BTreeMap<DeviceId, u64> = BTreeMap::new();
            for w in &o.writes {
                assert_ne!(
                    w.id.origin, me,
                    "{}: wrote its own item back (echo)",
                    p.name
                );
                assert_eq!(
                    w.from, w.id.origin,
                    "{}: item not from its origin (forwarded)",
                    p.name
                );
                assert!(
                    seen.insert(w.id),
                    "{}: item {:?} written twice",
                    p.name,
                    w.id
                );
                let prev = last_counter.insert(w.id.origin, w.id.counter);
                assert!(
                    prev.is_none_or(|c| c < w.id.counter),
                    "{}: older item overwrote newer",
                    p.name
                );
            }
            // The core's own account of what it offered and was offered.
            for e in &o.diag {
                match e {
                    DiagnosticEvent::Sync(nibble_sync::Event::OfferDecided {
                        peer,
                        id: Some(id),
                        ..
                    }) => assert_eq!(
                        &id.origin.0,
                        peer.as_bytes(),
                        "{}: a peer offered an item it did not originate",
                        p.name
                    ),
                    DiagnosticEvent::Sync(nibble_sync::Event::AckReceived { id, .. }) => {
                        assert_eq!(
                            &id.origin.0,
                            me.as_bytes(),
                            "{}: we offered a foreign item",
                            p.name
                        )
                    }
                    DiagnosticEvent::Sync(nibble_sync::Event::LocalSkipped { reason }) => {
                        panic!("{}: a local copy was skipped: {reason:?}", p.name)
                    }
                    _ => {}
                }
            }
        });
        let (mut applied_total, mut written_from) = (0, BTreeMap::<DeviceId, u64>::new());
        p.observe(|o| {
            for w in &o.writes {
                *written_from.entry(w.from).or_default() += 1;
            }
        });
        for q in ids.iter().filter(|q| **q != me) {
            let c = p.counters(*q);
            assert_eq!(
                c.foreign_offers, 0,
                "{}: foreign offers from a peer",
                p.name
            );
            // Items travel only from their origin: what peer q offered us is at most what q
            // created, and what we offered q is at most what we created.
            let qi = ids.iter().position(|x| x == q).unwrap();
            assert!(
                c.offers_received <= submitted[qi] + 64,
                "{}: offers from {qi}",
                p.name
            );
            assert!(
                c.offers_sent <= submitted[k] + 64,
                "{}: offers to {qi}",
                p.name
            );
            assert_eq!(
                c.applied,
                written_from.get(q).copied().unwrap_or(0),
                "{}",
                p.name
            );
            applied_total += c.applied;
        }
        assert_eq!(
            applied_total as usize,
            p.write_count(),
            "{}: applied vs writes",
            p.name
        );
        assert_eq!(diag.pin_failures, 0, "{}", p.name);
    }
    eprintln!(
        "mesh test: {copies} copies + final converged and verified in {:.1?}; per node writes {:?}, created {:?}",
        started.elapsed(),
        net.peers.iter().map(Peer::write_count).collect::<Vec<_>>(),
        submitted
    );
}

#[test]
fn random_copies_converge_without_loops_echoes_or_forwarding() {
    run(500, 100);
}

#[test]
#[ignore = "10k copies: cargo test --release -p nibble-testkit --test mesh -- --ignored --nocapture random_copies_10k"]
fn random_copies_10k() {
    run(10_000, 100);
}

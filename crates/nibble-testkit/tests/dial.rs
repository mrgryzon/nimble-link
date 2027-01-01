// SPDX-License-Identifier: GPL-3.0-or-later
//! Simultaneous dial at the core level. Two paired cores that start at the same
//! moment, each with the other's address, always end with exactly one session, the one the
//! lower device ID initiated (03 §3.4). The transport-level version with raw
//! transports is `nibble-transport/tests/dial.rs`.

#![allow(clippy::print_stderr)]

use std::time::{Duration, Instant};

use nibble_core::{DeviceKind, DiagnosticEvent};
use nibble_testkit::harness::{Peer, WAIT, pair, restart_together, test_config};

const ROUNDS: usize = 25;

#[test]
fn simultaneous_start_converges_on_the_lower_ids_connection() {
    let root = tempfile::tempdir().unwrap();
    let mut peers: Vec<Peer> = ["a", "b"]
        .iter()
        .map(|n| {
            let mut cfg = test_config(&root.path().join(n), n, DeviceKind::Desktop);
            // No grace for the higher ID: both sides dial at once, the case dedup exists for.
            cfg.transport.dial.hi_grace_ms = 0;
            cfg.transport.dial.hi_jitter_ms = 0;
            cfg.transport.dial.stagger_ms = 0;
            Peer::start_with(cfg)
        })
        .collect();
    pair(&peers[0], &peers[1]);
    let (lo, hi) = if peers[0].id().as_bytes() < peers[1].id().as_bytes() {
        (0, 1)
    } else {
        (1, 0)
    };
    let (lo_id, hi_id) = (peers[lo].id(), peers[hi].id());
    let mut raced = 0;

    for round in 0..ROUNDS {
        let (first, rest) = peers.split_at_mut(1);
        restart_together(&mut [&mut first[0], &mut rest[0]]);
        let (lo_p, hi_p) = (&peers[lo], &peers[hi]);

        // Settle: one session each, the lower ID's connection (it dialed on the lower side).
        let deadline = Instant::now() + WAIT;
        loop {
            let sessions = |p: &Peer| p.core().diagnostics().sessions;
            let (ls, hs) = (sessions(lo_p), sessions(hi_p));
            if ls.len() == 1 && hs.len() == 1 && ls[0].we_dialed && !hs[0].we_dialed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "round {round}: no convergence: {ls:?} / {hs:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // And it stays that way: nothing flips afterwards.
        std::thread::sleep(Duration::from_millis(300));
        for (p, other, dialed) in [(lo_p, hi_id, true), (hi_p, lo_id, false)] {
            let s = p.core().diagnostics().sessions;
            assert_eq!(s.len(), 1, "round {round}");
            assert_eq!(
                (s[0].peer, s[0].we_dialed),
                (other, dialed),
                "round {round}"
            );
        }
        // How often the race really produced two connections (informational).
        let ups = |p: &Peer| {
            p.observe(|o| {
                o.diag
                    .iter()
                    .filter(|e| matches!(e, DiagnosticEvent::SessionUp { .. }))
                    .count()
            })
        };
        if ups(lo_p) > 1 || ups(hi_p) > 1 {
            raced += 1;
        }
        // The surviving session carries data.
        let text = format!("round {round}");
        lo_p.copy(&text);
        hi_p.wait_clipboard(&text);
        hi_p.copy(&format!("{text} back"));
        lo_p.wait_clipboard(&format!("{text} back"));
    }
    eprintln!("simultaneous dial: {raced} of {ROUNDS} rounds had two connections before dedup");
}

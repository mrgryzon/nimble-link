// SPDX-License-Identifier: GPL-3.0-or-later
//! Two peers pair (every role and device-kind combination), sync both ways and
//! reconnect after a restart. In-process cores over loopback (harness).

use nibble_core::{DeviceKind, PeerState, SubmitResult};
use nibble_testkit::harness::{Net, pair};

/// Pairing works for every combination of responder and initiator device kind (PC = Desktop,
/// PHONE), each side sees the other's kind, and text syncs in both directions.
#[test]
fn pair_and_sync_both_ways_for_every_role_and_kind() {
    for r_kind in [DeviceKind::Desktop, DeviceKind::Phone] {
        for i_kind in [DeviceKind::Desktop, DeviceKind::Phone] {
            let net = Net::new(&[r_kind, i_kind]);
            let (r, i) = (&net.peers[0], &net.peers[1]);
            pair(r, i);
            let what = format!("responder {r_kind:?}, initiator {i_kind:?}");

            let seen_by_r = r.core().peer(&i.id()).expect("R stores I");
            let seen_by_i = i.core().peer(&r.id()).expect("I stores R");
            assert_eq!(seen_by_r.kind, i_kind, "{what}");
            assert_eq!(seen_by_i.kind, r_kind, "{what}");
            assert_eq!(
                seen_by_r.fingerprint_short,
                i.core().identity().fingerprint_short
            );
            assert_eq!(
                seen_by_i.fingerprint_short,
                r.core().identity().fingerprint_short
            );

            assert_eq!(r.copy("from the responder"), SubmitResult::Queued);
            let w = i.wait_clipboard("from the responder");
            assert_eq!((w.from, w.id.origin), (r.id(), r.id()), "{what}");
            assert_eq!(i.copy("from the initiator"), SubmitResult::Queued);
            let w = r.wait_clipboard("from the initiator");
            assert_eq!((w.from, w.id.origin), (i.id(), i.id()), "{what}");
        }
    }
}

/// Either side restarting (same data directory) finds the other again without re-pairing, and
/// the restarted side's item counters continue (05 §5.1).
#[test]
fn reconnect_after_either_side_restarts() {
    let mut net = Net::new(&[DeviceKind::Desktop, DeviceKind::Phone]);
    pair(&net.peers[0], &net.peers[1]);
    let (a_id, b_id) = (net.peers[0].id(), net.peers[1].id());
    net.peers[0].copy("before");
    net.peers[1].wait_clipboard("before");

    for victim in [0usize, 1, 0] {
        let other = 1 - victim;
        net.peers[victim].restart();
        assert_eq!(net.peers[0].id(), a_id);
        assert_eq!(net.peers[1].id(), b_id);
        // The survivor sees the session end and come back; the restarted side reconnects.
        let (v, o) = (&net.peers[victim], &net.peers[other]);
        v.wait_connected(o.id());
        o.wait_connected(v.id());
        assert_ne!(
            v.core().peer(&o.id()).unwrap().state,
            PeerState::Unconfirmed
        );

        let text = format!("after restart of {victim}");
        v.copy(&text);
        let w = o.wait_clipboard(&text);
        assert_eq!(w.from, v.id());
        assert!(
            w.id.counter > 1000,
            "counter continues after the reserved block"
        );
        let reply = format!("reply to {victim}");
        o.copy(&reply);
        v.wait_clipboard(&reply);
    }
}

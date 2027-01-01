// SPDX-License-Identifier: GPL-3.0-or-later
//! Dial rule and duplicate resolution over real loopback (03 §3.5).

mod common;

use std::time::Duration;

use common::*;
use nibble_transport::{CloseCode, SessionEnd, TransportEvent};

const WAIT: Duration = Duration::from_secs(5);

/// Both sides dial at once (no grace for the higher ID); the session that survives is always
/// the one the lower device ID initiated, and exactly one survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_dials_converge_to_lower_id_connection() {
    let mut flaps = 0;
    for _ in 0..50 {
        let mut cfg = test_config(LOOPBACK4);
        cfg.dial.hi_grace_ms = 0;
        cfg.dial.hi_jitter_ms = 0;
        let mut a = Node::start(cfg.clone()).await;
        let mut b = Node::start(cfg).await;
        a.trust(&b);
        b.trust(&a);
        a.t.set_addresses(b.device(), vec![b.addr()], false);
        b.t.set_addresses(a.device(), vec![a.addr()], false);
        a.session_up(WAIT).await;
        b.session_up(WAIT).await;
        let a_is_lo = a.device() < b.device();
        // A session on the higher ID's connection may come up first and is then replaced
        // (`SessionDown{Replaced}` + `SessionUp`); the converged state is the lower ID's.
        let want_a = vec![(b.device(), a_is_lo)];
        let want_b = vec![(a.device(), !a_is_lo)];
        let converge = async {
            while a.t.sessions().await != want_a || b.t.sessions().await != want_b {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(WAIT, converge)
            .await
            .expect("converged");
        // ... and stays converged, with a working session.
        tokio::time::sleep(Duration::from_millis(50)).await;
        a.t.ping(b.device(), WAIT).await.expect("ping");
        assert_eq!(a.t.sessions().await, want_a);
        assert_eq!(b.t.sessions().await, want_b);
        for n in [&mut a, &mut b] {
            while let Ok(e) = n.ev.try_recv() {
                if let TransportEvent::SessionDown { reason, .. } = e {
                    // The side that resolved the duplicate reports `Replaced`, the other one
                    // sees the `DUPLICATE_CONNECTION` close.
                    assert!(
                        matches!(
                            reason,
                            SessionEnd::Replaced
                                | SessionEnd::PeerClosed(CloseCode::DuplicateConnection)
                        ),
                        "{reason:?}"
                    );
                    flaps += 1;
                }
            }
        }
        // Shutdown waits for the draining period; do not serialize the iterations on it.
        tokio::spawn(async move {
            tokio::join!(a.t.shutdown(), b.t.shutdown());
        });
    }
    // Transient sessions do occur with zero grace; the rule is about the converged state.
    assert!(flaps <= 2 * 50, "{flaps}");
}

#[tokio::test]
async fn reconnects_after_the_session_ends() {
    let (mut a, mut b) = session_pair().await;
    b.t.close_session(a.device(), nibble_transport::CloseCode::NoError);
    a.expect(WAIT, |e| {
        matches!(e, TransportEvent::SessionDown { .. }).then_some(())
    })
    .await;
    // Backoff in the test config is 100 ms .. 1 s.
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
}

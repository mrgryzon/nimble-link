// SPDX-License-Identifier: GPL-3.0-or-later
//! `lo` notices that the session it dialed is dead when `hi` dials again (03 §3.4).

mod common;

use std::time::Duration;

use common::*;
use nibble_crypto::Identity;
use nibble_transport::{SessionEnd, TransportEvent};
use tokio::time::Instant;

const WAIT: Duration = Duration::from_secs(5);

/// Two identities, the lower device ID first.
fn lo_and_hi() -> (Identity, Identity) {
    let (a, b) = (Identity::generate(), Identity::generate());
    if a.device_id() < b.device_id() {
        (a, b)
    } else {
        (b, a)
    }
}

fn copy(id: &Identity) -> Identity {
    Identity::from_secret_bytes(&*id.secret_bytes()).unwrap()
}

/// `hi` vanishes without closing (its runtime stops, so it never sends again) and comes back
/// with the same identity. The idle timeout is the default 300 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarted_peer_is_connected_again() {
    let (lo_id, hi_id) = lo_and_hi();
    let hi_key = copy(&hi_id);
    let mut lo = Node::with_identity(test_config(LOOPBACK4), lo_id).await;

    // Only `lo` learns an address, so `lo` dials the first session.
    let old = tokio::runtime::Runtime::new().unwrap();
    let lo_pk = lo.pk();
    let hi = old
        .spawn(async move {
            let hi = Node::with_identity(test_config(LOOPBACK4), hi_key).await;
            hi.pins.insert(lo_pk);
            hi.t.set_peer(lo_pk, None);
            hi
        })
        .await
        .unwrap();
    lo.trust(&hi);
    lo.t.set_addresses(hi.device(), vec![hi.addr()], false);
    assert!(lo.session_up(WAIT).await.we_dialed);

    let old_addr = hi.addr();
    old.shutdown_background();
    drop(hi);

    // The same port, as after a restart of the daemon.
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind.port = old_addr.port();
    let mut hi = Node::with_identity(cfg, hi_id).await;
    let restarted = Instant::now();
    hi.trust(&lo);
    hi.t.set_addresses(lo.device(), vec![lo.addr()], false);

    let limit = Duration::from_secs(10);
    let reason = lo
        .expect(limit, |e| match e {
            TransportEvent::SessionDown { reason, .. } => Some(*reason),
            _ => None,
        })
        .await;
    assert_eq!(reason, SessionEnd::TimedOut);
    lo.session_up(limit).await;
    hi.session_up(limit).await;
    assert!(restarted.elapsed() < limit, "{:?}", restarted.elapsed());
    lo.t.ping(hi.device(), WAIT).await.expect("ping");
}

/// A second connection with `hi`'s key while the session is alive: it is turned away, the probe
/// is answered and the session stays.
#[tokio::test]
async fn live_session_survives_a_duplicate() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.probe = Duration::from_secs(1);
    cfg.timeouts.probe_interval = Duration::from_millis(200);
    let (lo_id, hi_id) = lo_and_hi();
    let second = copy(&hi_id);
    let mut lo = Node::with_identity(cfg, lo_id).await;
    let mut hi = Node::with_identity(test_config(LOOPBACK4), hi_id).await;
    lo.trust(&hi);
    hi.trust(&lo);
    lo.t.set_addresses(hi.device(), vec![hi.addr()], false);
    lo.session_up(WAIT).await;
    hi.session_up(WAIT).await;

    // Quiet for longer than the interval, so that the duplicate does start a probe.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let raw = Raw::new(second);
    let conn = raw.session(&lo.pk(), lo.addr()).await.expect("connect");
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    write_env(&mut send, &hello(0)).await;
    tokio::time::timeout(WAIT, conn.closed())
        .await
        .expect("closed as a duplicate");

    lo.quiet(Duration::from_secs(2), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
    lo.t.ping(hi.device(), WAIT).await.expect("ping");
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Smoke test with real clipboards: two daemons on loopback, each on its own headless sway
//! (wlr/ext data-control), paired; `wl-copy` on A shows up in `wl-paste` on B and back.
//! Skips when sway or wl-clipboard is missing.
#![allow(clippy::print_stderr)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Sway, WAIT, WaylandAt, loopback, pair, until};
use nibble_core::RecvMode;
use nibble_daemon::daemon::GrantChanges;
use nibble_daemon::daemon::{self, Running};
use nibble_daemon::glue::{BackendState, Connector};

async fn node(sway: &Sway, dir: &std::path::Path, name: &str) -> Running {
    let conn: Arc<dyn Connector> = Arc::new(WaylandAt(sway.socket.clone()));
    let run = daemon::start(loopback(dir, name), Some(conn))
        .await
        .expect("daemon starts");
    assert!(
        until(WAIT, || run.daemon.glue().status().state
            == BackendState::Running)
        .await,
        "the Wayland backend connects"
    );
    run
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wl_copy_on_one_daemon_pastes_on_the_other() {
    let (Some(sa), Some(sb)) = (Sway::start(), Sway::start()) else {
        return;
    };
    let t0 = Instant::now();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = node(&sa, da.path(), "a").await;
    let b = node(&sb, db.path(), "b").await;
    pair(&a.daemon, &b.daemon).await;

    sa.wl_copy("smoke from a");
    assert!(
        until(WAIT, || sb.wl_paste(&[]).as_deref() == Some("smoke from a")).await,
        "B's clipboard gets A's copy"
    );
    // The applied item is marked, so B does not send it back as its own; a copy on B goes to A.
    tokio::time::sleep(Duration::from_millis(300)).await;
    sb.wl_copy("smoke from b");
    assert!(
        until(WAIT, || sa.wl_paste(&[]).as_deref() == Some("smoke from b")).await,
        "A's clipboard gets B's copy"
    );
    eprintln!("wayland smoke took {:?}", t0.elapsed());
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copied_png_pastes_on_the_other_daemon_byte_for_byte() {
    let (Some(sa), Some(sb)) = (Sway::start(), Sway::start()) else {
        return;
    };
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = node(&sa, da.path(), "a").await;
    let b = node(&sb, db.path(), "b").await;
    pair(&a.daemon, &b.daemon).await;

    let png = |salt: u8| {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend((v.len()..20 << 20).map(|i| (i % 251) as u8 ^ salt));
        v
    };
    for (from, to, salt) in [(&sa, &sb, 1), (&sb, &sa, 2)] {
        let data = png(salt);
        let t0 = Instant::now();
        from.wl_copy_type(&data, "image/png");
        assert!(
            until(WAIT, || to.wl_paste_type("image/png").as_ref()
                == Some(&data))
            .await,
            "the image arrives with equal bytes"
        );
        eprintln!(
            "20 MiB image from clipboard to clipboard took {:?}",
            t0.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    a.shutdown().await;
    b.shutdown().await;
}

/// Asked first: the copy waits on B; taken, it is on B's clipboard and does not go back to A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_waits_is_pasted_only_once_taken_and_is_not_sent_back() {
    let (Some(sa), Some(sb)) = (Sway::start(), Sway::start()) else {
        return;
    };
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = node(&sa, da.path(), "a").await;
    let b = node(&sb, db.path(), "b").await;
    pair(&a.daemon, &b.daemon).await;
    let a_id = a.daemon.core().identity().device_id;
    let ask = GrantChanges {
        recv: Some(RecvMode::Ask),
        ..GrantChanges::default()
    };
    b.daemon.set_peer_grants(&a_id, ask).unwrap();

    sb.wl_copy("b's own");
    tokio::time::sleep(Duration::from_millis(500)).await;
    sa.wl_copy("waits on b");
    assert!(
        until(WAIT, || !b.daemon.waiting_clips().is_empty()).await,
        "it waits"
    );
    assert_ne!(sb.wl_paste(&[]).as_deref(), Some("waits on b"));
    let id = b.daemon.waiting_clips()[0].id.clone();
    let received = |d: &nibble_daemon::daemon::Daemon| {
        let peers = d.diagnostics().peer_counters;
        peers
            .iter()
            .map(|p| p.counters["OffersReceived"])
            .sum::<u64>()
    };
    let before = received(&a.daemon);
    b.daemon.take_clip(&id).unwrap();
    assert!(
        until(WAIT, || sb.wl_paste(&[]).as_deref() == Some("waits on b")).await,
        "taken, it is on the clipboard"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(received(&a.daemon), before, "not sent back");
    assert!(b.daemon.waiting_clips().is_empty());
    a.shutdown().await;
    b.shutdown().await;
}

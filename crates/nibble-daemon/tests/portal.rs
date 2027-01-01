// SPDX-License-Identifier: GPL-3.0-or-later
//! The daemon with `--backend portal` inside the headless GNOME session of
//! `nibble-clipboard/tests/portal-headless/run.sh` (which sets the `NIBBLE_PORTAL_*` variables
//! and runs this test as well). `#[ignore]`.
//!
//! Flow: daemon A (portal, real consent dialog clicked through AT-SPI) and daemon B (fake
//! clipboard) are paired on loopback. A GTK4 copy on A reaches B; a copy on B is readable by a
//! GTK4 client on A; after a restart of A the stored token restores the session with no dialog
//! (nobody clicks, so a dialog would hang the test).
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Counting, SeqConnector, loopback, pair, until};
use nibble_clipboard::FakeBackend;
use nibble_daemon::daemon::{self, Running};
use nibble_daemon::glue::BackendState;
use nibble_daemon::settings::BackendChoice;

fn env(name: &str) -> String {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} not set: run tests/portal-headless/run.sh"))
}

async fn start_a(dir: &std::path::Path) -> Running {
    let mut o = loopback(dir, "gnome-a");
    o.backend = Some(BackendChoice::Portal);
    daemon::start(o, None).await.expect("daemon A starts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the headless GNOME session of nibble-clipboard/tests/portal-headless/run.sh"]
async fn daemon_with_portal_backend_syncs_in_headless_gnome() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    let scripts = env("NIBBLE_PORTAL_SCRIPTS");
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();

    // The consent dialog is clicked after a few seconds; the daemon must be up before.
    let s2 = scripts.clone();
    let clicker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(6));
        let out = Command::new("python3")
            .args([
                &format!("{s2}/dialog.py"),
                "click",
                "Allow Remote Interaction",
                "Share",
            ])
            .output()
            .expect("dialog.py");
        println!("dialog: {}", String::from_utf8_lossy(&out.stdout).trim());
    });
    let t0 = Instant::now();
    let a = start_a(dir_a.path()).await;
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "start must not wait for the consent dialog"
    );
    assert_eq!(a.daemon.glue_status().state, BackendState::Connecting);
    assert!(
        until(Duration::from_secs(60), || a.daemon.glue_status().state
            == BackendState::Running)
        .await,
        "portal backend running: {:?}",
        a.daemon.glue_status()
    );
    clicker.join().unwrap();
    assert_eq!(a.daemon.glue_status().backend.as_deref(), Some("portal"));
    assert!(
        dir_a.path().join("secrets/portal-restore-token").is_file(),
        "restore token in the SecretStore"
    );

    let fake_b = Counting::new(FakeBackend::new());
    let b = daemon::start(
        loopback(dir_b.path(), "fake-b"),
        Some(SeqConnector::one(&fake_b)),
    )
    .await
    .expect("daemon B starts");
    pair(&a.daemon, &b.daemon).await;

    // A copy within the first second would be taken for the state at attach.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // 1. A Wayland-native copy on A reaches B.
    let mut vkbd = Command::new("python3")
        .args([&format!("{scripts}/vkbd.py"), "90", "3"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut gtk = Command::new("python3")
        .args([
            &format!("{scripts}/gtk-source.py"),
            "nibble-daemon-text",
            "12",
            "6",
        ])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        until(Duration::from_secs(40), || fake_b
            .fake
            .writes()
            .iter()
            .any(|(t, _)| t == "nibble-daemon-text"))
        .await,
        "the copy on GNOME reaches B; A: {:?}; B wrote {:?}",
        a.daemon.glue_status(),
        fake_b
            .fake
            .writes()
            .iter()
            .map(|w| w.0.clone())
            .collect::<Vec<_>>()
    );
    let _ = gtk.kill();
    let _ = gtk.wait();

    // A password whose owner exits comes back from Mutter without its hint: still not sent (SR3-10).
    let submitted = |s: &nibble_daemon::glue::GlueStatus| {
        let c = s.counters;
        c.captured + c.rejected_by_core
    };
    let before = submitted(&a.daemon.glue_status());
    let mut owner = Command::new("python3")
        .arg(env("NIBBLE_PORTAL_OFFER"))
        .args(["nibble-secret", "1", "exit", "text/plain;charset=utf-8"])
        .arg(nibble_clipboard::SENSITIVE_HINT_MIME)
        .env("GDK_BACKEND", "x11")
        .env("DISPLAY", env("NIBBLE_PORTAL_X_DISPLAY"))
        .env("XAUTHORITY", env("NIBBLE_PORTAL_X_AUTH"))
        .spawn()
        .unwrap();
    let skipped = until(Duration::from_secs(20), || {
        a.daemon.glue_status().counters.skipped_sensitive >= 2
    })
    .await;
    let _ = owner.wait();
    let status = a.daemon.glue_status();
    assert_eq!(submitted(&status), before, "nothing submitted: {status:?}");
    assert!(skipped, "the password and its copy are skipped: {status:?}");

    // 2. A copy on B is written through the portal and readable by a GTK client.
    fake_b.fake.simulate_foreign_copy("nibble-from-b");
    assert!(
        until(Duration::from_secs(20), || a
            .daemon
            .glue_status()
            .counters
            .applied
            >= 1)
        .await,
        "A applies B's item"
    );
    // GNOME reports stale events before our own one; wait for it like the backend test.
    assert!(
        until(Duration::from_secs(20), || a
            .daemon
            .glue_status()
            .counters
            .echo_marker
            >= 1)
        .await,
        "A sees its own write: {:?}",
        a.daemon.glue_status()
    );
    let st = Command::new("python3")
        .args([&env("NIBBLE_PORTAL_READER"), "nibble-from-b", "2"])
        .stdout(Stdio::inherit())
        .status()
        .unwrap();
    assert!(st.success(), "GTK reader did not get the text");
    let _ = vkbd.kill();
    let _ = vkbd.wait();

    // 3. Restart A: the token restores the session with no dialog (nobody clicks).
    a.shutdown().await;
    let t1 = Instant::now();
    let a2 = start_a(dir_a.path()).await;
    assert!(
        until(Duration::from_secs(10), || a2.daemon.glue_status().state
            == BackendState::Running)
        .await,
        "restored without a dialog: {:?}",
        a2.daemon.glue_status()
    );
    println!("restore took {:?}", t1.elapsed());
    a2.shutdown().await;
    b.shutdown().await;
}

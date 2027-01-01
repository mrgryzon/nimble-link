// SPDX-License-Identifier: GPL-3.0-or-later
//! Two daemons (each a real core on loopback, separate data directories, fake clipboards, no
//! D-Bus) paired through the daemon API and syncing through the glue.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Counting, SeqConnector, WAIT, loopback, pair, until};
use nibble_clipboard::{ClipboardEvent, FakeBackend};
use nibble_daemon::daemon::{self, Running, SettingsChange};
use nibble_daemon::glue::BackendState;

struct Node {
    run: Running,
    fake: Counting,
    _dir: tempfile::TempDir,
}

async fn node(name: &str, initial: Option<&str>) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let fake = Counting::new(match initial {
        Some(t) => FakeBackend::with_initial_text(t),
        None => FakeBackend::new(),
    });
    let run = daemon::start(loopback(dir.path(), name), Some(SeqConnector::one(&fake)))
        .await
        .expect("daemon starts");
    Node {
        run,
        fake,
        _dir: dir,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_copy_syncs_and_the_echo_stays_home() {
    let a = node("a", Some("old state of a")).await;
    let b = node("b", None).await;
    pair(&a.run.daemon, &b.run.daemon).await;
    let a_id = a.run.daemon.core().identity().device_id;

    a.fake.fake.simulate_foreign_copy("copied on a");
    assert!(
        until(WAIT, || b.fake.fake.writes().len() == 1).await,
        "b writes a's copy"
    );
    let (text, opts) = b.fake.fake.writes()[0].clone();
    assert_eq!(text, "copied on a");
    let marker = opts.marker.expect("marker");
    assert!(marker.starts_with(&format!("{a_id}.")), "{marker}");
    assert!(!opts.sensitive);

    // B saw its own write (marker): not resubmitted, so nothing comes back to A.
    assert!(
        until(WAIT, || b.run.daemon.glue_status().counters.echo_marker
            == 1)
        .await
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(a.fake.fake.writes().is_empty(), "no echo to the origin");
    assert_eq!(b.run.daemon.glue_status().counters.captured, 0);
    // A's initial clipboard was never synced.
    assert!(
        b.fake
            .fake
            .writes()
            .iter()
            .all(|(t, _)| t != "old state of a")
    );

    // The other direction.
    b.fake.fake.simulate_foreign_copy("copied on b");
    assert!(until(WAIT, || a.fake.fake.writes().len() == 1).await);
    assert_eq!(a.fake.fake.writes()[0].0, "copied on b");

    // Send now on A reads the current selection (b's item, received): refused.
    assert!(a.run.daemon.send_clipboard_now().await.is_err());

    // A copies something else and then b's text again: both reach B.
    a.fake.fake.simulate_foreign_copy("something else");
    assert!(until(WAIT, || b.fake.fake.writes().len() == 2).await);
    a.fake.fake.simulate_foreign_copy("copied on b");
    assert!(until(WAIT, || b.fake.fake.writes().len() == 3).await);
    assert_eq!(b.fake.fake.writes()[2].0, "copied on b");
    // B copies an image, which A never hears of; A's next copy of the same text is written.
    b.fake.fake.simulate_copy_mimes(&["image/png"], b"png");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    a.fake.fake.simulate_foreign_copy("copied on b");
    assert!(until(WAIT, || b.fake.fake.writes().len() == 4).await);
    // Nothing bounces.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.fake.fake.writes().len(), 1);
    assert_eq!(b.fake.fake.writes().len(), 4);

    a.run.shutdown().await;
    b.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_now_sends_the_initial_state_and_pause_holds_everything() {
    let a = node("a", Some("there before the daemon")).await;
    let b = node("b", None).await;
    pair(&a.run.daemon, &b.run.daemon).await;
    a.run.daemon.send_clipboard_now().await.expect("send now");
    assert!(until(WAIT, || b.fake.fake.writes().len() == 1).await);
    assert_eq!(b.fake.fake.writes()[0].0, "there before the daemon");

    // B pauses: A's next copy is not applied on B.
    b.run.daemon.set_paused(true).unwrap();
    assert!(b.run.daemon.paused());
    a.fake.fake.simulate_foreign_copy("while b is paused");
    assert!(
        until(WAIT, || b.run.daemon.glue_status().counters.dropped_paused
            == 1)
        .await
    );
    assert_eq!(b.fake.fake.writes().len(), 1);

    // A pauses: its copies are not captured.
    a.run
        .daemon
        .set_settings(SettingsChange {
            paused: Some(true),
            ..SettingsChange::default()
        })
        .unwrap();
    b.run.daemon.set_paused(false).unwrap();
    a.fake.fake.simulate_foreign_copy("while a is paused");
    assert!(
        until(WAIT, || a.run.daemon.glue_status().counters.ignored_paused
            == 1)
        .await
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.fake.fake.writes().len(), 1);

    // Sensitive copies on A are skipped without being read.
    a.run.daemon.set_paused(false).unwrap();
    let reads = a.fake.reads();
    a.fake.fake.simulate_sensitive_copy("hunter2");
    assert!(
        until(WAIT, || a
            .run
            .daemon
            .glue_status()
            .counters
            .skipped_sensitive
            == 1)
        .await
    );
    assert_eq!(a.fake.reads(), reads);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.fake.fake.writes().len(), 1);

    a.run.shutdown().await;
    b.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_persist_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Counting::new(FakeBackend::new());
    let r = daemon::start(loopback(dir.path(), "p"), Some(SeqConnector::one(&fake)))
        .await
        .unwrap();
    r.daemon
        .set_settings(SettingsChange {
            name: Some("renamed".into()),
            paused: Some(true),
            sync_sensitive: Some(true),
            text_cap_bytes: Some(4096),
            extra_local_prefixes: Some(vec!["10.99.0.0/16".parse().unwrap()]),
            ..SettingsChange::default()
        })
        .unwrap();
    assert!(matches!(
        r.daemon.set_settings(SettingsChange {
            text_cap_bytes: Some(10),
            ..SettingsChange::default()
        }),
        Err(daemon::DaemonError::InvalidSetting(_))
    ));
    assert!(until(WAIT, || r.daemon.settings().name == "renamed").await);
    r.shutdown().await;
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(dir.path().join("daemon.json"))
            .unwrap()
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);

    let fake = Counting::new(FakeBackend::new());
    let o = daemon::Options {
        name: None,
        ..loopback(dir.path(), "p")
    };
    let r = daemon::start(o, Some(SeqConnector::one(&fake)))
        .await
        .unwrap();
    let s = r.daemon.settings();
    assert_eq!(s.name, "renamed");
    assert!(s.paused && s.sync_sensitive);
    assert_eq!(s.text_cap_bytes, 4096);
    assert_eq!(s.extra_local_prefixes, ["10.99.0.0/16"]);
    assert!(r.daemon.glue_status().paused);
    r.shutdown().await;
}

/// GNOME's "stop sharing", then a new start of the daemon with the same data.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_sharing_lasts_as_long_as_the_user_chose() {
    let dir = tempfile::tempdir().unwrap();
    let start = async |connector: &Arc<SeqConnector>| {
        daemon::start(loopback(dir.path(), "a"), Some(connector.clone()))
            .await
            .expect("daemon starts")
    };
    let state = |r: &Running| r.daemon.glue_status().state;
    let in_state =
        async |r: &Running, want: BackendState| assert!(until(WAIT, || state(r) == want).await);
    let file = dir.path().join("daemon.json");
    let remembered = |stopped: bool| {
        let want = format!("\"sharing_stopped\": {stopped}");
        std::fs::read_to_string(&file).is_ok_and(|s| s.contains(&want))
    };
    let stay = |r: &Running, on: bool| {
        r.daemon
            .set_settings(SettingsChange {
                stay_stopped: Some(on),
                ..SettingsChange::default()
            })
            .unwrap();
    };
    let fake = || Counting::new(FakeBackend::new());

    // As it is by default: the next start shares again.
    let first = fake();
    let run = start(&SeqConnector::one(&first)).await;
    in_state(&run, BackendState::Running).await;
    first.fake.simulate_end(ClipboardEvent::Stopped);
    assert!(until(WAIT, || remembered(true)).await);
    run.shutdown().await;
    let second = fake();
    let run = start(&SeqConnector::one(&second)).await;
    in_state(&run, BackendState::Running).await;
    assert!(until(WAIT, || remembered(false)).await);

    // A stop just before the daemon ends is the logout.
    stay(&run, true);
    second.fake.simulate_end(ClipboardEvent::Stopped);
    in_state(&run, BackendState::Stopped).await;
    run.shutdown().await;
    let third = fake();
    let run = start(&SeqConnector::one(&third)).await;
    in_state(&run, BackendState::Running).await;

    // Stopped by the user: it stays so over starts, until it is allowed again.
    third.fake.simulate_end(ClipboardEvent::Stopped);
    assert!(until(WAIT, || remembered(true)).await);
    run.shutdown().await;
    for _ in 0..2 {
        let connector = SeqConnector::one(&fake());
        let run = start(&connector).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(state(&run), BackendState::Stopped);
        assert_eq!(connector.connects(), 0);
        run.shutdown().await;
    }
    let run = start(&SeqConnector::one(&fake())).await;
    run.daemon.retry_backend();
    in_state(&run, BackendState::Running).await;
    assert!(until(WAIT, || remembered(false)).await);
    run.shutdown().await;
    let run = start(&SeqConnector::one(&fake())).await;
    in_state(&run, BackendState::Running).await;
    run.shutdown().await;
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! The clipboard glue against fake backends and a recording sink (no core, no D-Bus).

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{Counting, Recorder, SeqConnector, fast_restart, until};
use nibble_clipboard::{ClipboardEvent, FakeBackend, MARKER_MIME, TEXT_UTF8_MIME};
use nibble_core::{
    ClearClip, ClipSource, Content, DeviceId, ImageFormat, ItemId, NoopNotifier, Notification,
    RemoteClip, Sensitivity,
};
use nibble_daemon::glue::{BackendState, Glue, GlueEvent, GlueSettings, KEEP_FOR, SendNowError};
use tokio::sync::mpsc;

const W: Duration = Duration::from_secs(5);

fn peer() -> DeviceId {
    DeviceId::from_bytes(&[9; 16]).unwrap()
}

fn item(counter: u64) -> ItemId {
    ItemId {
        origin: peer(),
        counter,
    }
}

fn remote(counter: u64, text: &str, sensitive: bool) -> RemoteClip {
    RemoteClip {
        id: item(counter),
        from: peer(),
        content: Content::Text(text.into()),
        sensitive,
        ttl_seconds: if sensitive { 30 } else { 0 },
    }
}

struct T {
    glue: Glue,
    events: mpsc::UnboundedReceiver<GlueEvent>,
    sink: Arc<Recorder>,
    conn: Arc<SeqConnector>,
}

async fn start_with(backends: Vec<Result<Counting, String>>, s: GlueSettings) -> T {
    let sink = Arc::new(Recorder::default());
    let conn = SeqConnector::new(backends);
    let (glue, events) = Glue::spawn(
        Some(conn.clone()),
        sink.clone(),
        Arc::new(NoopNotifier),
        s,
        fast_restart(),
    );
    assert!(
        until(W, || glue.status().state == BackendState::Running).await,
        "running: {:?}",
        glue.status()
    );
    T {
        glue,
        events,
        sink,
        conn,
    }
}

async fn start(c: &Counting) -> T {
    start_with(vec![Ok(c.clone())], GlueSettings::default()).await
}

/// Let queued events be processed.
async fn settle(g: &Glue) {
    // A send-now round trip goes through the same queue after everything before it.
    let _ = g.send_now().await;
}

#[tokio::test]
async fn initial_state_is_not_synced_but_send_now_sends_it() {
    let c = Counting::new(FakeBackend::with_initial_text("from before"));
    let t = start(&c).await;
    settle(&t.glue).await;
    // settle() is itself a send-now, so exactly one submission, from it.
    let clips = t.sink.0.lock().unwrap().clone();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].content.text(), Some("from before"));
    assert_eq!(clips[0].source, ClipSource::Manual);
    assert_eq!(t.glue.status().counters.captured, 1);
}

#[tokio::test]
async fn initial_state_alone_is_never_read() {
    let c = Counting::new(FakeBackend::with_initial_text("from before"));
    let t = start(&c).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(c.reads(), 0);
    assert!(t.sink.texts().is_empty());
}

#[tokio::test]
async fn foreign_copy_is_submitted_with_the_right_flags() {
    let c = Counting::new(FakeBackend::new());
    let mut t = start(&c).await;
    c.fake.simulate_foreign_copy("hello");
    assert!(until(W, || t.sink.texts() == ["hello"]).await);
    let clip = t.sink.0.lock().unwrap()[0].clone();
    assert_eq!(clip.sensitivity, Sensitivity::Normal);
    assert_eq!(clip.source, ClipSource::Auto);
    assert!(!clip.own_write && !clip.excluded_from_remote);
    assert_eq!(t.events.recv().await, Some(GlueEvent::Captured { len: 5 }));
    // Non-text and cleared selections are ignored.
    c.fake.simulate_copy_mimes(&["image/png"], b"png");
    c.fake.simulate_clear_by_other();
    settle(&t.glue).await;
    assert_eq!(t.sink.texts(), ["hello"]);
}

#[tokio::test]
async fn sensitive_copy_is_skipped_without_reading() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_sensitive_copy("hunter2");
    assert!(until(W, || t.glue.status().counters.skipped_sensitive == 1).await);
    assert_eq!(c.reads(), 0, "content never read");
    assert!(t.sink.texts().is_empty());
    // "Send now" refuses it too, still without reading.
    assert_eq!(t.glue.send_now().await, Err(SendNowError::Sensitive));
    assert_eq!(c.reads(), 0);
}

#[tokio::test]
async fn sensitive_opt_in_reads_and_marks_it() {
    let c = Counting::new(FakeBackend::new());
    let s = GlueSettings {
        sync_sensitive: true,
        ..GlueSettings::default()
    };
    let t = start_with(vec![Ok(c.clone())], s).await;
    c.fake.simulate_sensitive_copy("hunter2");
    assert!(until(W, || t.sink.texts() == ["hunter2"]).await);
    assert_eq!(
        t.sink.0.lock().unwrap()[0].sensitivity,
        Sensitivity::Sensitive
    );
}

#[tokio::test]
async fn remote_item_is_written_with_marker_and_its_echo_ignored() {
    let c = Counting::new(FakeBackend::new());
    let mut t = start(&c).await;
    t.glue.remote_clip(remote(4, "from peer", false));
    assert_eq!(
        t.events.recv().await,
        Some(GlueEvent::Applied {
            id: item(4),
            from: peer()
        })
    );
    let w = c.fake.writes();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].0, "from peer");
    assert_eq!(w[0].1.marker.as_deref(), Some(item(4).to_string().as_str()));
    assert!(!w[0].1.sensitive);
    assert!(c.fake.current_mimes().iter().any(|m| m == MARKER_MIME));
    assert!(c.fake.current_mimes().iter().any(|m| m == TEXT_UTF8_MIME));
    // The fake reports our own write with the marker: ignored (layer a), not read.
    assert!(until(W, || t.glue.status().counters.echo_marker == 1).await);
    assert_eq!(c.reads(), 0);
    // A clipboard manager re-offers the same text without the marker: layer b.
    c.fake.simulate_foreign_copy("from peer");
    assert!(until(W, || t.glue.status().counters.echo_hash == 1).await);
    assert!(t.sink.texts().is_empty(), "never resubmitted");
    // "Send now" on a received item is refused (direct only).
    assert_eq!(t.glue.send_now().await, Err(SendNowError::OwnItem));
    // A new foreign copy goes through.
    c.fake.simulate_foreign_copy("mine");
    assert!(until(W, || t.sink.texts() == ["mine"]).await);
}

#[tokio::test]
async fn sensitive_remote_item_gets_the_hint() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    t.glue.remote_clip(remote(1, "pw", true));
    assert!(until(W, || c.fake.writes().len() == 1).await);
    assert!(c.fake.writes()[0].1.sensitive);
    assert!(
        c.fake
            .current_mimes()
            .iter()
            .any(|m| m == nibble_clipboard::SENSITIVE_HINT_MIME)
    );
    drop(t);
}

#[tokio::test]
async fn pause_stops_capture_and_apply() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    let paused = GlueSettings {
        paused: true,
        ..GlueSettings::default()
    };
    t.glue.set_settings(paused);
    c.fake.simulate_foreign_copy("while paused");
    t.glue.remote_clip(remote(1, "incoming", false));
    assert!(
        until(W, || {
            let s = t.glue.status();
            s.counters.ignored_paused == 1 && s.counters.dropped_paused == 1
        })
        .await
    );
    assert!(t.glue.status().paused);
    assert_eq!(c.reads(), 0);
    assert!(c.fake.writes().is_empty());
    assert!(t.sink.texts().is_empty());
    t.glue.set_settings(GlueSettings::default());
    c.fake.simulate_foreign_copy("resumed");
    assert!(until(W, || t.sink.texts() == ["resumed"]).await);
    t.glue.remote_clip(remote(2, "incoming 2", false));
    assert!(until(W, || c.fake.writes().len() == 1).await);
}

#[tokio::test]
async fn ttl_clear_only_when_the_clipboard_still_holds_the_item() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    // Our item is still there: cleared.
    t.glue.remote_clip(remote(1, "pw", true));
    assert!(until(W, || c.fake.owns_selection()).await);
    t.glue.clear_clip(ClearClip::for_text(item(1), "pw"));
    assert!(until(W, || t.glue.status().counters.cleared == 1).await);
    assert!(!c.fake.owns_selection());

    // Someone copied over it: not cleared.
    t.glue.remote_clip(remote(2, "pw2", true));
    assert!(until(W, || c.fake.owns_selection()).await);
    c.fake.simulate_foreign_copy("user text");
    settle(&t.glue).await;
    t.glue.clear_clip(ClearClip::for_text(item(2), "pw2"));
    settle(&t.glue).await;
    assert_eq!(t.glue.status().counters.cleared, 1);
    assert!(c.fake.current_mimes().iter().all(|m| m != MARKER_MIME));

    // A newer item replaced it: the old item's TTL does not clear the new one.
    t.glue.remote_clip(remote(3, "a", true));
    t.glue.remote_clip(remote(4, "b", true));
    assert!(until(W, || c.fake.writes().len() == 4).await);
    t.glue.clear_clip(ClearClip::for_text(item(3), "a"));
    // Same item ID but different content (cannot happen; defence in depth): not cleared.
    t.glue.clear_clip(ClearClip::for_text(item(4), "not b"));
    settle(&t.glue).await;
    assert_eq!(t.glue.status().counters.cleared, 1);
    assert!(c.fake.owns_selection());
    t.glue.clear_clip(ClearClip::for_text(item(4), "b"));
    assert!(until(W, || t.glue.status().counters.cleared == 2).await);
}

#[tokio::test]
async fn too_large_copies_are_not_submitted() {
    let c = Counting::new(FakeBackend::new());
    let s = GlueSettings {
        text_cap: 1024,
        ..GlueSettings::default()
    };
    let t = start_with(vec![Ok(c.clone())], s).await;
    c.fake.simulate_foreign_copy(&"x".repeat(1025));
    assert!(until(W, || t.glue.status().counters.too_large == 1).await);
    assert!(t.sink.texts().is_empty());
    assert_eq!(
        t.glue.send_now().await,
        Err(SendNowError::TooLarge { max: 1024 })
    );
}

#[tokio::test]
async fn lost_backend_restarts_with_redetection() {
    let first = Counting::new(FakeBackend::new());
    let second = Counting::new(FakeBackend::with_initial_text("state of the new session"));
    let t = start_with(
        vec![
            Ok(first.clone()),
            Err("compositor not back yet".into()),
            Ok(second.clone()),
        ],
        GlueSettings::default(),
    )
    .await;
    assert_eq!(t.conn.connects(), 1);
    first.fake.simulate_loss("compositor gone");
    assert!(
        until(W, || t.conn.connects() == 3
            && t.glue.status().state == BackendState::Running)
        .await
    );
    let s = t.glue.status();
    assert_eq!(s.counters.restarts, 1);
    assert!(first.fake.is_shut_down());
    // The new backend's initial state is not synced; its copies are.
    second.fake.simulate_foreign_copy("after restart");
    assert!(until(W, || t.sink.texts() == ["after restart"]).await);
    // A received item goes to the new backend.
    t.glue.remote_clip(remote(1, "in", false));
    assert!(until(W, || second.fake.writes().len() == 1).await);
    assert!(first.fake.writes().is_empty());
}

#[tokio::test]
async fn no_backend_left_keeps_retrying_with_backoff() {
    let only = Counting::new(FakeBackend::new());
    let t = start_with(vec![Ok(only.clone())], GlueSettings::default()).await;
    only.fake.simulate_loss("gone");
    assert!(until(W, || t.glue.status().state == BackendState::Unavailable).await);
    // 50 ms, 100, 200, 400, 400 ...: a handful of attempts in a second, not hundreds.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let n = t.conn.connects();
    assert!((3..=8).contains(&n), "{n} connects");
    assert_eq!(
        t.glue.status().last_error.as_deref(),
        Some("no backend left")
    );
    t.glue.remote_clip(remote(1, "in", false));
    assert!(until(W, || t.glue.status().counters.apply_failed == 1).await);
    assert_eq!(t.glue.send_now().await, Err(SendNowError::NoBackend));
}

#[tokio::test]
async fn shutdown_shuts_the_backend_down() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    t.glue.shutdown().await;
    assert!(c.fake.is_shut_down());
}

#[tokio::test]
async fn disabled_glue_reports_disabled() {
    let (g, _ev) = Glue::spawn(
        None,
        Arc::new(Recorder::default()),
        Arc::new(NoopNotifier),
        GlueSettings::default(),
        fast_restart(),
    );
    assert_eq!(g.status().state, BackendState::Disabled);
    assert_eq!(g.send_now().await, Err(SendNowError::NoBackend));
}

#[tokio::test]
async fn stale_resend_after_an_empty_event_is_not_submitted_again() {
    // The GNOME portal quirk (ADR 0011 #41): empty event, then the previous text again.
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.sink.texts() == ["same"]).await);
    c.fake.simulate_clear_by_other();
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.glue.status().counters.duplicate_skipped == 1).await);
    assert_eq!(t.sink.texts(), ["same"]);
    // Different text goes through, and then "same" is a new copy again.
    c.fake.simulate_foreign_copy("other");
    assert!(until(W, || t.sink.texts() == ["same", "other"]).await);
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.sink.texts() == ["same", "other", "same"]).await);
}

#[tokio::test]
async fn the_same_text_copied_again_later_is_submitted_again() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.sink.texts() == ["same"]).await);
    // At once: a clipboard manager that takes the copy over.
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.glue.status().counters.duplicate_skipped == 1).await);
    // Later: the user, who may have something else on the phone by now.
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    c.fake.simulate_foreign_copy("same");
    assert!(until(W, || t.sink.texts() == ["same", "same"]).await);
}

#[tokio::test]
async fn received_text_copied_again_after_another_copy_is_submitted() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    t.glue.remote_clip(remote(1, "from peer", false));
    assert!(until(W, || t.glue.status().counters.echo_marker == 1).await);
    c.fake.simulate_foreign_copy("mine");
    assert!(until(W, || t.sink.texts() == ["mine"]).await);
    c.fake.simulate_foreign_copy("from peer");
    assert!(until(W, || t.sink.texts() == ["mine", "from peer"]).await);
}

/// A connector whose connect never finishes (a portal consent dialog nobody answers).
struct Hanging;

impl nibble_daemon::glue::Connector for Hanging {
    fn connect(
        &self,
    ) -> nibble_clipboard::BoxFuture<
        '_,
        Result<nibble_daemon::glue::Connected, nibble_daemon::glue::ConnectError>,
    > {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn a_pending_connect_does_not_block_the_glue() {
    let sink = Arc::new(Recorder::default());
    let (glue, _events) = Glue::spawn(
        Some(Arc::new(Hanging)),
        sink,
        Arc::new(NoopNotifier),
        GlueSettings::default(),
        fast_restart(),
    );
    assert_eq!(glue.status().state, BackendState::Connecting);
    // Commands are answered while the connect waits.
    let r = tokio::time::timeout(W, glue.send_now())
        .await
        .expect("answered");
    assert_eq!(r, Err(SendNowError::NoBackend));
    glue.remote_clip(remote(1, "dropped", false));
    glue.reconnect();
    tokio::time::timeout(W, glue.shutdown())
        .await
        .expect("shutdown");
}

/// SR3-01: the password is on the clipboard before the event of the text is handled.
#[tokio::test]
async fn password_copied_right_after_text_is_not_sent() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_foreign_copy("plain");
    c.fake.simulate_sensitive_copy("hunter2");
    // Once from the read, once from the password's own event.
    assert!(until(W, || t.glue.status().counters.skipped_sensitive == 2).await);
    assert_eq!(c.reads(), 1);
    assert!(t.sink.texts().is_empty());
}

#[tokio::test]
async fn password_found_by_the_read_is_marked_with_the_opt_in() {
    let c = Counting::new(FakeBackend::new());
    let s = GlueSettings {
        sync_sensitive: true,
        ..GlueSettings::default()
    };
    let t = start_with(vec![Ok(c.clone())], s).await;
    c.fake.simulate_foreign_copy("plain");
    c.fake.simulate_sensitive_copy("hunter2");
    assert!(until(W, || !t.sink.texts().is_empty()).await);
    let clips = t.sink.0.lock().unwrap().clone();
    assert!(clips.iter().all(|k| k.content.text() == Some("hunter2")));
    assert!(
        clips
            .iter()
            .all(|k| k.sensitivity == Sensitivity::Sensitive)
    );
}

#[tokio::test]
async fn send_now_does_not_send_a_password_that_replaced_the_text() {
    let c = Counting::new(FakeBackend::with_initial_text("plain"));
    let t = start(&c).await;
    tokio::time::sleep(Duration::from_millis(50)).await; // the initial event is handled
    // Commands go first, so the password's event is still waiting when this one is handled.
    c.fake.simulate_sensitive_copy("hunter2");
    assert_eq!(t.glue.send_now().await, Err(SendNowError::Sensitive));
    assert_eq!(c.reads(), 1, "refused by the read, not by the event");
    assert!(t.sink.texts().is_empty());
}

#[tokio::test]
async fn our_marker_seen_only_by_the_read_is_an_echo() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_foreign_copy("plain");
    c.fake.simulate_marked_copy("from another instance");
    assert!(until(W, || t.glue.status().counters.echo_marker == 1).await);
    assert_eq!(t.glue.status().counters.echo_hash, 1);
    assert_eq!(c.reads(), 1);
    assert!(t.sink.texts().is_empty());
}

#[tokio::test]
async fn a_change_during_the_read_waits_for_the_next_event_and_send_now_retries_once() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.changed.store(1, Ordering::SeqCst);
    c.fake.simulate_foreign_copy("old");
    assert!(until(W, || t.glue.status().counters.changed_during_read == 1).await);
    assert!(t.sink.texts().is_empty());
    c.changed.store(2, Ordering::SeqCst);
    assert_eq!(t.glue.send_now().await, Err(SendNowError::Changed));
    c.changed.store(1, Ordering::SeqCst);
    assert_eq!(t.glue.send_now().await, Ok(()));
    assert_eq!(t.sink.texts(), ["old"]);
}

/// SR3-06: a backend that never answers, not even to `shutdown`, is replaced.
#[tokio::test(start_paused = true)]
async fn a_backend_that_never_answers_is_lost() {
    let backends: Vec<_> = (0..4).map(|_| Counting::new(FakeBackend::new())).collect();
    let t = start_with(
        backends.iter().cloned().map(Ok).collect(),
        GlueSettings::default(),
    )
    .await;
    let running = |restarts| {
        let s = t.glue.status();
        s.state == BackendState::Running && s.counters.restarts == restarts
    };
    // A read,
    backends[0].stuck.store(true, Ordering::SeqCst);
    backends[0].fake.simulate_foreign_copy("x");
    assert!(until(W, || running(1)).await, "{:?}", t.glue.status());
    // a write,
    backends[1].stuck.store(true, Ordering::SeqCst);
    t.glue.remote_clip(remote(1, "in", false));
    assert!(until(W, || running(2)).await, "{:?}", t.glue.status());
    assert_eq!(t.glue.status().counters.apply_failed, 1);
    // and a TTL clear.
    t.glue.remote_clip(remote(2, "pw", true));
    assert!(until(W, || backends[2].fake.owns_selection()).await);
    backends[2].stuck.store(true, Ordering::SeqCst);
    t.glue.clear_clip(ClearClip::for_text(item(2), "pw"));
    assert!(until(W, || running(3)).await, "{:?}", t.glue.status());
    // The last one works.
    backends[3].fake.simulate_foreign_copy("alive");
    assert!(until(W, || t.sink.texts() == ["alive"]).await);
}

/// systemd kills the daemon 10 s after SIGTERM.
#[tokio::test(start_paused = true)]
async fn shutdown_does_not_wait_for_a_stuck_backend() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.stuck.store(true, Ordering::SeqCst);
    c.fake.simulate_foreign_copy("x");
    assert!(until(W, || c.reads() == 1).await);
    let t0 = tokio::time::Instant::now();
    t.glue.shutdown().await;
    assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
}

/// SR3-03: pausing and turning "sync passwords" off reach the core, after the copies before.
#[tokio::test]
async fn switching_sync_off_forgets_the_own_item() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_foreign_copy("before");
    assert!(until(W, || t.sink.texts() == ["before"]).await);
    let calls = || t.sink.1.lock().unwrap().clone();
    let on = GlueSettings {
        sync_sensitive: true,
        ..GlueSettings::default()
    };

    t.glue.set_settings(on);
    settle(&t.glue).await;
    assert_eq!(calls(), [], "turning something on forgets nothing");

    let before = t.sink.texts().len();
    let paused = GlueSettings { paused: true, ..on };
    t.glue.set_settings(paused);
    assert!(
        until(W, || calls() == [(before, false)]).await,
        "{:?}",
        calls()
    );
    // Unchanged or resumed: nothing more.
    t.glue.set_settings(paused);
    t.glue.set_settings(on);
    settle(&t.glue).await;
    assert_eq!(calls().len(), 1);

    let before = t.sink.texts().len();
    t.glue.set_settings(GlueSettings::default());
    assert!(until(W, || calls().len() == 2).await);
    assert_eq!(calls()[1], (before, true), "only a sensitive item");
}

/// The core counts the time of the newest received item only: when that one is not written, the
/// password before it would stay for good.
#[tokio::test]
async fn a_password_goes_when_a_newer_item_is_not_written() {
    let paused = GlueSettings {
        paused: true,
        ..GlueSettings::default()
    };
    for pause in [true, false] {
        let c = Counting::new(FakeBackend::new());
        let t = start(&c).await;
        let newer = |n| {
            t.glue.set_settings(if pause {
                paused
            } else {
                GlueSettings::default()
            });
            c.no_write.store(!pause, Ordering::SeqCst);
            t.glue.remote_clip(remote(n, "newer", false));
        };
        t.glue.remote_clip(remote(1, "pw", true));
        assert!(until(W, || c.fake.owns_selection()).await);
        newer(2);
        assert!(until(W, || !c.fake.owns_selection()).await);
        assert!(until(W, || t.glue.status().counters.cleared == 1).await);

        // A normal item stays, and so does what the user copied over a password.
        c.no_write.store(false, Ordering::SeqCst);
        t.glue.set_settings(GlueSettings::default());
        t.glue.remote_clip(remote(3, "normal", false));
        assert!(until(W, || c.fake.owns_selection()).await);
        newer(4);
        settle(&t.glue).await;
        assert!(c.fake.owns_selection());
        c.no_write.store(false, Ordering::SeqCst);
        t.glue.set_settings(GlueSettings::default());
        t.glue.remote_clip(remote(5, "pw2", true));
        assert!(until(W, || c.fake.writes().len() == 3).await);
        c.fake.simulate_foreign_copy("mine");
        newer(6);
        settle(&t.glue).await;
        assert!(!c.fake.current_mimes().is_empty());
        assert_eq!(t.glue.status().counters.cleared, 1);
    }
}

/// Notifications, as raised.
#[derive(Default)]
struct Notes(std::sync::Mutex<Vec<Notification>>);

impl nibble_core::Notifier for Notes {
    fn notify(&self, n: Notification) {
        self.0.lock().unwrap().push(n);
    }
}

async fn start_noted(backends: &[&Counting]) -> (T, Arc<Notes>) {
    let sink = Arc::new(Recorder::default());
    let conn = SeqConnector::new(backends.iter().map(|c| Ok((*c).clone())).collect());
    let notes = Arc::new(Notes::default());
    let (glue, events) = Glue::spawn(
        Some(conn.clone()),
        sink.clone(),
        notes.clone(),
        GlueSettings::default(),
        fast_restart(),
    );
    assert!(until(W, || glue.status().state == BackendState::Running).await);
    let t = T {
        glue,
        events,
        sink,
        conn,
    };
    (t, notes)
}

fn backend() -> Counting {
    Counting::new(FakeBackend::new())
}

fn written(c: &Counting) -> Vec<String> {
    c.fake.writes().into_iter().map(|w| w.0).collect()
}

#[tokio::test]
async fn stopped_by_the_user_waits_for_reconnect_and_says_so_once() {
    let (c, d) = (backend(), backend());
    let (t, notes) = start_noted(&[&c, &d]).await;
    c.fake.simulate_end(ClipboardEvent::Stopped);
    assert!(until(W, || t.glue.status().state == BackendState::Stopped).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(t.conn.connects(), 1, "no reconnect");
    assert_eq!(*notes.0.lock().unwrap(), [Notification::ClipboardStopped]);
    t.glue.reconnect();
    assert!(until(W, || t.glue.status().state == BackendState::Running).await);
}

#[tokio::test]
async fn a_screen_lock_reconnects_at_once_without_a_notification() {
    let (c, d) = (backend(), backend());
    let (t, notes) = start_noted(&[&c, &d]).await;
    c.fake.simulate_end(ClipboardEvent::Locked);
    assert!(until(W, || t.conn.connects() == 2).await);
    assert!(until(W, || t.glue.status().state == BackendState::Running).await);
    assert!(notes.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_access_has_its_own_state() {
    struct Refused;
    impl nibble_daemon::glue::Connector for Refused {
        fn connect(
            &self,
        ) -> nibble_clipboard::BoxFuture<
            '_,
            Result<nibble_daemon::glue::Connected, nibble_daemon::glue::ConnectError>,
        > {
            Box::pin(async {
                Err(nibble_daemon::glue::ConnectError {
                    backend: "portal".into(),
                    reason: "clipboard access was not allowed".into(),
                    retry: false,
                    denied: true,
                })
            })
        }
    }
    let notes = Arc::new(Notes::default());
    let (glue, _events) = Glue::spawn(
        Some(Arc::new(Refused)),
        Arc::new(Recorder::default()),
        notes.clone(),
        GlueSettings::default(),
        fast_restart(),
    );
    assert!(until(W, || glue.status().state == BackendState::Denied).await);
    assert_eq!(*notes.0.lock().unwrap(), [Notification::ClipboardStopped]);
}

/// The backend goes with `end`, `items` arrive, then there is a new one: what that is given.
async fn received_after(
    end: ClipboardEvent,
    items: Vec<RemoteClip>,
    meanwhile: impl FnOnce(&Glue),
) -> Vec<String> {
    let (c, d) = (backend(), backend());
    let (t, _) = start_noted(&[&c]).await;
    c.fake.simulate_end(end);
    assert!(until(W, || t.glue.status().state != BackendState::Running).await);
    for item in items {
        t.glue.remote_clip(item);
    }
    meanwhile(&t.glue);
    settle(&t.glue).await;
    t.conn.queue.lock().unwrap().push_back(Ok(d.clone()));
    t.glue.reconnect();
    assert!(until(W, || t.glue.status().state == BackendState::Running).await);
    settle(&t.glue).await;
    assert!(written(&c).is_empty());
    written(&d)
}

async fn received_meanwhile(items: Vec<RemoteClip>, meanwhile: impl FnOnce(&Glue)) -> Vec<String> {
    received_after(ClipboardEvent::Locked, items, meanwhile).await
}

#[tokio::test]
async fn nothing_is_kept_after_the_user_stopped_it() {
    let items = vec![remote(1, "old", false)];
    let got = received_after(ClipboardEvent::Stopped, items, |_| {}).await;
    assert!(got.is_empty());
}

#[tokio::test]
async fn the_newest_item_received_without_a_backend_is_applied_later() {
    let items = vec![remote(1, "old", false), remote(2, "new", false)];
    assert_eq!(received_meanwhile(items, |_| {}).await, ["new"]);
}

#[tokio::test]
async fn a_password_is_not_kept_and_drops_the_older_item() {
    let items = vec![remote(1, "old", false), remote(2, "pw", true)];
    assert!(received_meanwhile(items, |_| {}).await.is_empty());
}

#[tokio::test]
async fn a_kept_item_goes_with_pause_and_with_its_peer() {
    let items = || vec![remote(1, "old", false)];
    let paused = |g: &Glue| {
        g.set_settings(GlueSettings {
            paused: true,
            ..GlueSettings::default()
        });
        g.set_settings(GlueSettings::default());
    };
    assert!(received_meanwhile(items(), paused).await.is_empty());
    assert!(
        received_meanwhile(items(), |g| g.forget_from(peer()))
            .await
            .is_empty()
    );
    let other = DeviceId::from_bytes(&[1; 16]).unwrap();
    assert_eq!(
        received_meanwhile(items(), move |g| g.forget_from(other)).await,
        ["old"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_kept_item_expires() {
    for (after, kept) in [(KEEP_FOR - Duration::from_secs(5), true), (KEEP_FOR, false)] {
        let (c, d) = (backend(), backend());
        let (t, _) = start_noted(&[&c]).await;
        c.fake.simulate_end(ClipboardEvent::Locked);
        assert!(until_paused(|| t.glue.status().state != BackendState::Running).await);
        t.glue.remote_clip(remote(1, "old", false));
        tokio::time::sleep(after).await;
        t.conn.queue.lock().unwrap().push_back(Ok(d.clone()));
        t.glue.reconnect();
        assert!(until_paused(|| t.glue.status().state == BackendState::Running).await);
        let _ = t.glue.send_now().await;
        assert_eq!(written(&d).len(), usize::from(kept));
    }
}

/// [`until`] under a paused clock.
async fn until_paused(done: impl Fn() -> bool) -> bool {
    for _ in 0..200 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn a_kept_item_goes_when_the_user_copies() {
    let c = backend();
    let (t, _) = start_noted(&[&c]).await;
    c.no_write.store(true, Ordering::SeqCst);
    t.glue.remote_clip(remote(1, "not written", false));
    settle(&t.glue).await;
    c.fake.simulate_foreign_copy("mine");
    assert!(until(W, || t.sink.texts() == ["mine"]).await);
    let d = backend();
    t.conn.queue.lock().unwrap().push_back(Ok(d.clone()));
    t.glue.reconnect();
    assert!(until(W, || t.conn.connects() == 2).await);
    assert!(until(W, || t.glue.status().state == BackendState::Running).await);
    settle(&t.glue).await;
    assert!(written(&d).is_empty());
}

#[tokio::test]
async fn an_item_whose_write_fails_as_the_backend_goes_is_kept() {
    let (c, d) = (backend(), backend());
    let (t, _) = start_noted(&[&c, &d]).await;
    c.no_write.store(true, Ordering::SeqCst);
    t.glue.remote_clip(remote(1, "during the lock", false));
    c.fake.simulate_end(ClipboardEvent::Locked);
    assert!(until(W, || written(&d) == ["during the lock"]).await);
}

/// The desktop keeps our password when the session ends; it is emptied when it is due.
#[tokio::test]
async fn a_password_left_behind_by_the_backend_is_emptied() {
    for due_while_away in [true, false] {
        let c = backend();
        // The next backend finds what the desktop kept.
        let d = Counting::new(FakeBackend::with_initial_text("pw"));
        let (t, _) = start_noted(&[&c]).await;
        t.glue.remote_clip(remote(1, "pw", true));
        assert!(until(W, || c.fake.owns_selection()).await);
        c.fake.simulate_end(ClipboardEvent::Stopped);
        assert!(until(W, || t.glue.status().state == BackendState::Stopped).await);
        t.conn.queue.lock().unwrap().push_back(Ok(d.clone()));
        let due = || t.glue.clear_clip(ClearClip::for_text(item(1), "pw"));
        if due_while_away {
            due();
            t.glue.reconnect();
        } else {
            t.glue.reconnect();
            assert!(until(W, || t.glue.status().state == BackendState::Running).await);
            due();
        }
        assert!(until(W, || written(&d) == [""]).await, "{due_while_away}");
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\npixels";

fn remote_image(counter: u64, sensitive: bool) -> RemoteClip {
    RemoteClip {
        content: Content::Image {
            format: ImageFormat::Png,
            data: PNG.into(),
        },
        ..remote(counter, "", sensitive)
    }
}

#[tokio::test(start_paused = true)]
async fn a_copied_image_is_submitted_and_text_wins() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    c.fake.simulate_copy_mimes(&["image/png", "text/html"], PNG);
    settle(&t.glue).await;
    let clips = t.sink.0.lock().unwrap().clone();
    assert_eq!(clips.len(), 1);
    assert!(matches!(
        &clips[0].content,
        Content::Image { format: ImageFormat::Png, data } if data[..] == *PNG
    ));
    c.fake
        .simulate_copy_mimes(&["image/png", "text/plain"], b"cell");
    settle(&t.glue).await;
    assert_eq!(t.sink.texts(), ["cell"]);
}

/// File managers offer the files' paths as text: sent, they would only replace what the other
/// device has on its clipboard.
#[tokio::test(start_paused = true)]
async fn a_copy_of_files_is_not_sent_as_their_paths() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    let files = ["text/uri-list", "text/plain;charset=utf-8"];
    for text in [
        "/home/user/a b.png",
        "/home/user/a.png\n/home/user/b.png\n",
        "file:///home/user/a.png\r\n",
    ] {
        c.fake.simulate_copy_mimes(&files, text.as_bytes());
        tokio::time::sleep(W).await;
    }
    assert!(t.sink.texts().is_empty());
    // A link dragged or copied as a list, a path copied as text, and what the user asks for.
    c.fake.simulate_copy_mimes(&files, b"https://example.org/");
    tokio::time::sleep(W).await;
    c.fake.simulate_foreign_copy("/etc/hosts");
    tokio::time::sleep(W).await;
    c.fake.simulate_copy_mimes(&files, b"/home/user/a.png");
    tokio::time::sleep(W).await;
    t.glue.send_now().await.unwrap();
    assert_eq!(
        t.sink.texts(),
        ["https://example.org/", "/etc/hosts", "/home/user/a.png"]
    );
}

#[tokio::test(start_paused = true)]
async fn images_switched_off_are_not_read() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    t.glue.set_settings(GlueSettings {
        image_cap: 0,
        ..GlueSettings::default()
    });
    c.fake.simulate_copy_mimes(&["image/png"], PNG);
    settle(&t.glue).await;
    assert_eq!(c.reads(), 0);
    assert_eq!(t.glue.send_now().await, Err(SendNowError::Empty));
    assert!(t.sink.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_received_image_is_written_not_sent_back_and_cleared_when_due() {
    let c = Counting::new(FakeBackend::new());
    let t = start(&c).await;
    let clip = remote_image(1, true);
    t.glue.remote_clip(clip.clone());
    settle(&t.glue).await;
    let writes = c.fake.image_writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].0, "image/png");
    assert!(writes[0].1[..] == *PNG && writes[0].2.sensitive && writes[0].2.marker.is_some());
    assert_eq!(t.glue.send_now().await, Err(SendNowError::OwnItem));
    assert!(t.sink.0.lock().unwrap().is_empty());
    // Also when images were switched off meanwhile.
    t.glue.set_settings(GlueSettings {
        image_cap: 0,
        ..GlueSettings::default()
    });
    t.glue
        .clear_clip(ClearClip::for_content(clip.id, &clip.content));
    settle(&t.glue).await;
    assert!(!c.fake.owns_selection());
    assert_eq!(t.glue.status().counters.cleared, 1);
}

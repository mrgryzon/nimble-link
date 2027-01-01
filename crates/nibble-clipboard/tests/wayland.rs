// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests of the Wayland data-control backend against real headless compositors,
//! with `wl-copy` / `wl-paste` as the other application. Each suite starts one compositor and
//! runs the cases in order; a suite skips (passes with a note on stderr) when the compositor
//! binary is absent, unless CI lists it in `NIBBLE_REQUIRE_COMPOSITORS`. See
//! `tests/common/mod.rs` for the reusable compositor helper.
//!
//! Suites: sway (wlr only on 1.10, ext + wlr from 1.11), niri nested on Xvfb (ext and wlr, so
//! both protocols run), kwin `--virtual` (wlr only on Plasma 6.3, ext only from 6.5). With
//! `Auto` the expected backend is read from the globals the compositor advertises: ext if
//! present, else wlr (`NIBBLE_EXPECT_PROTO_<KIND>` pins them in CI).

#![cfg(feature = "wayland")]
#![allow(clippy::print_stderr)]

mod common;

use std::io::Read;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use common::{Compositor, Kind};
use nibble_clipboard::{
    BackendKind, ClipboardBackend, ClipboardError, ClipboardEvent, MARKER_MIME, ProtocolPreference,
    SENSITIVE_HINT_MIME, SelectionEvent, WaylandBackend, WriteOptions,
};
use tokio::sync::mpsc::Receiver;

const WAIT: Duration = Duration::from_secs(5);

struct Peer {
    be: Arc<WaylandBackend>,
    ev: Receiver<ClipboardEvent>,
}

impl Peer {
    async fn new(c: &Compositor, pref: ProtocolPreference) -> Peer {
        let be = WaylandBackend::connect_to_socket(&c.socket, pref)
            .await
            .expect("connect");
        let ev = be.take_events().expect("events");
        Peer { be, ev }
    }

    async fn next(&mut self) -> ClipboardEvent {
        tokio::time::timeout(WAIT, self.ev.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("event channel closed")
    }

    /// The next Selection event (skipping Cancelled/Failed, which are asserted separately).
    async fn next_sel(&mut self) -> SelectionEvent {
        loop {
            if let ClipboardEvent::Selection(s) = self.next().await {
                return s;
            }
        }
    }

    /// Waits for a Selection event satisfying `f`, skipping others.
    async fn sel_where(&mut self, f: impl Fn(&SelectionEvent) -> bool) -> SelectionEvent {
        loop {
            let s = self.next_sel().await;
            if f(&s) {
                return s;
            }
        }
    }

    async fn expect_quiet(&mut self, ms: u64) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(ms), self.ev.recv()).await
        {
            panic!("unexpected event: {ev:?}");
        }
    }
}

fn marker(n: u32) -> WriteOptions {
    WriteOptions {
        marker: Some(format!("TESTORIGIN.{n}")),
        sensitive: false,
    }
}

async fn suite(kind: Kind, pref: ProtocolPreference) {
    let Some(mut c) = Compositor::start(kind) else {
        return;
    };
    let globals = c.advertised();
    let want = match pref {
        ProtocolPreference::Ext => BackendKind::ExtDataControl,
        ProtocolPreference::Wlr => BackendKind::WlrDataControl,
        // Auto prefers ext when the compositor advertises it.
        _ if globals.contains(&"ext") => BackendKind::ExtDataControl,
        _ => BackendKind::WlrDataControl,
    };
    assert!(
        globals.contains(&if want == BackendKind::ExtDataControl {
            "ext"
        } else {
            "wlr"
        }),
        "compositor does not advertise the protocol under test: {globals:?}"
    );
    eprintln!("globals {globals:?}");
    eprintln!("suite {kind:?} {pref:?} -> {want}");

    case("initial_event_empty", initial_event_empty(&c, pref, want)).await;
    case("initial_event_existing", initial_event_existing(&c, pref)).await;
    case("foreign_copy_and_read", foreign_copy_and_read(&c, pref)).await;
    case("primary_is_ignored", primary_is_ignored(&c, pref)).await;
    case("read_cap_too_large", read_cap_too_large(&c, pref)).await;
    case("read_no_text_and_empty", read_no_text_and_empty(&c, pref)).await;
    case("own_write_visible_to_others", own_write_visible(&c, pref)).await;
    case("sensitive_hint", sensitive_hint(&c, pref)).await;
    case("cancel_when_replaced", cancel_when_replaced(&c, pref)).await;
    case("clear_only_ours", clear_only_ours(&c, pref)).await;
    case("large_write_1mib", large_write_1mib(&c, pref)).await;
    case("images", images(&c, pref)).await;
    case(
        "events_flow_while_serving",
        events_flow_while_serving(&c, pref),
    )
    .await;
    case("read_reports_its_offer", read_reports_its_offer(&c, pref)).await;
    case("burst_without_draining", burst_without_draining(&c, pref)).await;
    case(
        "shutdown_drops_selection",
        shutdown_drops_selection(&c, pref),
    )
    .await;
    case(
        "compositor_kill_is_lost",
        compositor_kill_is_lost(&mut c, pref),
    )
    .await;
}

/// A PNG signature and then bytes that do not repeat at any chunk size.
fn png(len: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend((v.len()..len).map(|i| (i % 251) as u8));
    v
}

async fn images(c: &Compositor, pref: ProtocolPreference) {
    const LEN: usize = 20 << 20;
    let data = png(LEN);
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await; // initial
    c.wl_copy(&data, &["--type", "image/png"]);
    let s = p.sel_where(|s| s.image_mime().is_some()).await;
    assert_eq!(s.image_mime(), Some("image/png"), "{s:?}");
    assert_eq!(p.be.read_text(LEN).await, Err(ClipboardError::NoText));
    let t = std::time::Instant::now();
    let got = p.be.read_image(LEN).await.unwrap();
    eprintln!("    read 20 MiB in {:?}", t.elapsed());
    assert!(got.data == data && got.mime == "image/png" && !got.sensitive && !got.own_marker);
    assert_eq!(
        p.be.read_image(LEN - 1).await,
        Err(ClipboardError::TooLarge { max_bytes: LEN - 1 })
    );

    // Text wins.
    c.wl_copy(b"text", &[]);
    p.sel_where(|s| s.text_mime().is_some()).await;
    assert_eq!(p.be.read_image(LEN).await, Err(ClipboardError::NoImage));

    let opts = WriteOptions {
        sensitive: true,
        ..marker(9)
    };
    p.be.write_image("image/png", data.clone().into(), opts)
        .await
        .unwrap();
    let s = p.sel_where(|s| s.own_marker).await;
    assert!(s.sensitive && s.image_mime() == Some("image/png"), "{s:?}");
    let mut types = c.wl_types();
    types.sort();
    let mut want = vec!["image/png", MARKER_MIME, SENSITIVE_HINT_MIME];
    want.sort_unstable();
    assert_eq!(types, want);
    let t = std::time::Instant::now();
    let pasted = c.wl_paste(&["--type", "image/png"]).expect("paste");
    eprintln!("    pasted 20 MiB in {:?}", t.elapsed());
    assert!(pasted == data);
    // Our own item reads back too (the daemon reads before it clears).
    let own = p.be.read_image(LEN).await.unwrap();
    assert!(own.data == data && own.own_marker && own.sensitive);
    assert_eq!(p.be.clear().await, Ok(true));
}

async fn case(name: &str, f: impl std::future::Future<Output = ()>) {
    eprintln!("  case {name}");
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .unwrap_or_else(|_| panic!("case {name} hung"));
}

async fn initial_event_empty(c: &Compositor, pref: ProtocolPreference, want: BackendKind) {
    c.wl_clear();
    let mut p = Peer::new(c, pref).await;
    assert_eq!(p.be.kind(), want);
    let s = p.next_sel().await;
    assert!(s.initial && s.mimes.is_empty() && !s.own_marker);
    p.expect_quiet(300).await; // exactly one initial event
    p.be.shutdown().await;
}

async fn initial_event_existing(c: &Compositor, pref: ProtocolPreference) {
    c.wl_copy(b"present before attach", &[]);
    let mut p = Peer::new(c, pref).await;
    let s = p.next_sel().await;
    assert!(s.initial, "{s:?}");
    assert!(s.text_mime().is_some(), "{s:?}");
    assert!(
        !s.is_foreign_text_change(),
        "initial is state, not a change"
    );
    // The state is readable.
    assert_eq!(
        p.be.read_text(1024).await.unwrap().text,
        "present before attach"
    );
    p.expect_quiet(300).await;
}

async fn foreign_copy_and_read(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await; // initial
    let text = "grüße 日本語 line1\nline2";
    c.wl_copy(text.as_bytes(), &[]);
    let s = p.next_sel().await;
    assert!(!s.initial && !s.own_marker && !s.sensitive, "{s:?}");
    assert!(s.is_foreign_text_change(), "{s:?}");
    assert!(
        s.mimes.iter().any(|m| m == "text/plain;charset=utf-8"),
        "{:?}",
        s.mimes
    );
    assert_eq!(p.be.read_text(1024).await.unwrap().text, text);
    // A second copy while the first offer is gone.
    c.wl_copy(b"second", &[]);
    p.next_sel().await;
    assert_eq!(p.be.read_text(1024).await.unwrap().text, "second");
}

async fn primary_is_ignored(c: &Compositor, pref: ProtocolPreference) {
    c.wl_clear();
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    c.wl_copy(b"primary only", &["--primary"]);
    p.expect_quiet(600).await;
    assert_eq!(p.be.read_text(64).await, Err(ClipboardError::Empty));
    // CLIPBOARD still works afterwards.
    c.wl_copy(b"clip", &[]);
    p.next_sel().await;
    assert_eq!(p.be.read_text(64).await.unwrap().text, "clip");
}

async fn read_cap_too_large(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    c.wl_copy(&vec![b'a'; 10_000], &[]);
    p.next_sel().await;
    assert_eq!(
        p.be.read_text(1024).await,
        Err(ClipboardError::TooLarge { max_bytes: 1024 })
    );
    assert_eq!(p.be.read_text(10_000).await.unwrap().text.len(), 10_000);
    assert_eq!(
        p.be.read_text(9_999).await,
        Err(ClipboardError::TooLarge { max_bytes: 9_999 })
    );
}

async fn read_no_text_and_empty(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    c.wl_copy(&[0x89, b'P', b'N', b'G'], &["--type", "image/png"]);
    let s = p.next_sel().await;
    assert!(
        s.text_mime().is_none() && !s.is_foreign_text_change(),
        "{s:?}"
    );
    assert_eq!(p.be.read_text(1024).await, Err(ClipboardError::NoText));
    c.wl_clear();
    let s = p.next_sel().await;
    assert!(s.mimes.is_empty());
    assert_eq!(p.be.read_text(1024).await, Err(ClipboardError::Empty));
    c.wl_copy(&[0xff, 0xfe, 0xfd], &["--type", "text/plain;charset=utf-8"]);
    p.next_sel().await;
    assert_eq!(p.be.read_text(1024).await, Err(ClipboardError::InvalidUtf8));
}

async fn own_write_visible(c: &Compositor, pref: ProtocolPreference) {
    let mut w = Peer::new(c, pref).await;
    let mut o = Peer::new(c, pref).await;
    w.next_sel().await;
    o.next_sel().await;
    w.be.write_text("hello from nibble".into(), marker(7))
        .await
        .unwrap();
    // wl-paste reads every offered text form.
    assert_eq!(c.wl_paste(&[]).as_deref(), Some(&b"hello from nibble"[..]));
    assert_eq!(
        c.wl_paste(&["--type", "text/plain;charset=utf-8"])
            .as_deref(),
        Some(&b"hello from nibble"[..])
    );
    assert_eq!(
        c.wl_paste(&["--type", "UTF8_STRING"]).as_deref(),
        Some(&b"hello from nibble"[..])
    );
    assert_eq!(
        c.wl_paste(&["--type", MARKER_MIME]).as_deref(),
        Some(&b"TESTORIGIN.7"[..])
    );
    assert!(c.wl_types().iter().any(|t| t == MARKER_MIME));
    assert!(!c.wl_types().iter().any(|t| t == SENSITIVE_HINT_MIME));
    // The writer sees its own event with the marker; a second instance sees it too.
    let s = w.sel_where(|s| s.own_marker).await;
    assert!(!s.is_foreign_text_change() && !s.sensitive);
    let s = o.sel_where(|s| s.own_marker).await;
    assert!(!s.initial && s.text_mime().is_some());
    // The other instance can read the content (and the daemon would ignore it by marker).
    assert_eq!(
        o.be.read_text(1024).await.unwrap().text,
        "hello from nibble"
    );
    // And the writer can read its own selection without deadlocking.
    assert_eq!(
        w.be.read_text(1024).await.unwrap().text,
        "hello from nibble"
    );
    // A write without marker offers none.
    w.be.write_text("plain".into(), WriteOptions::default())
        .await
        .unwrap();
    assert!(!c.wl_types().iter().any(|t| t == MARKER_MIME));
}

async fn sensitive_hint(c: &Compositor, pref: ProtocolPreference) {
    let mut w = Peer::new(c, pref).await;
    let mut o = Peer::new(c, pref).await;
    w.next_sel().await;
    o.next_sel().await;
    let opts = WriteOptions {
        marker: Some("TESTORIGIN.9".into()),
        sensitive: true,
    };
    w.be.write_text("s3cret".into(), opts).await.unwrap();
    let s = o.sel_where(|s| s.own_marker).await;
    assert!(s.sensitive, "{s:?}");
    assert!(c.wl_types().iter().any(|t| t == SENSITIVE_HINT_MIME));
    assert_eq!(
        c.wl_paste(&["--type", SENSITIVE_HINT_MIME]).as_deref(),
        Some(&b"secret"[..])
    );
    // A foreign sensitive copy: wl-copy with an explicit hint type is a separate selection, so
    // emulate a password manager through a second backend without marker.
    let opts = WriteOptions {
        marker: None,
        sensitive: true,
    };
    o.be.write_text("pw".into(), opts).await.unwrap();
    let s = w.sel_where(|s| s.sensitive && !s.own_marker).await;
    assert!(s.sensitive && !s.own_marker);
}

async fn cancel_when_replaced(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    p.be.write_text("mine".into(), marker(1)).await.unwrap();
    p.sel_where(|s| s.own_marker).await;
    c.wl_copy(b"theirs", &[]);
    let mut cancelled = false;
    let mut theirs = false;
    while !(cancelled && theirs) {
        match p.next().await {
            ClipboardEvent::Cancelled => cancelled = true,
            ClipboardEvent::Selection(s) if s.is_foreign_text_change() => theirs = true,
            ClipboardEvent::Selection(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(p.be.read_text(64).await.unwrap().text, "theirs");
    // Our own replacement of our own source is not a cancel.
    p.be.write_text("a".into(), marker(2)).await.unwrap();
    p.be.write_text("b".into(), marker(3)).await.unwrap();
    assert_eq!(c.wl_paste(&[]).as_deref(), Some(&b"b"[..]));
    loop {
        // Drain: no Cancelled may appear for the replaced-by-us source.
        match tokio::time::timeout(Duration::from_millis(400), p.ev.recv()).await {
            Err(_) => break,
            Ok(Some(ClipboardEvent::Cancelled)) => panic!("cancel for our own replacement"),
            Ok(Some(_)) => {}
            Ok(None) => panic!("closed"),
        }
    }
}

async fn clear_only_ours(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    assert_eq!(p.be.clear().await, Ok(false), "nothing of ours yet");
    p.be.write_text("to clear".into(), marker(4)).await.unwrap();
    p.sel_where(|s| s.own_marker).await;
    assert_eq!(p.be.clear().await, Ok(true));
    let s = p.sel_where(|s| s.mimes.is_empty()).await;
    assert!(!s.initial);
    assert!(c.wl_paste(&[]).is_none());
    assert_eq!(p.be.clear().await, Ok(false), "already cleared");
    // A foreign owner is left alone.
    p.be.write_text("ours".into(), marker(5)).await.unwrap();
    c.wl_copy(b"foreign", &[]);
    p.sel_where(|s| s.is_foreign_text_change()).await;
    assert_eq!(p.be.clear().await, Ok(false));
    assert_eq!(c.wl_paste(&[]).as_deref(), Some(&b"foreign"[..]));
}

async fn large_write_1mib(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    let text: String = (0..1_048_576u32)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    p.be.write_text(text.clone(), marker(6)).await.unwrap();
    let got = c.wl_paste(&[]).expect("wl-paste");
    assert_eq!(got.len(), text.len());
    assert!(got == text.as_bytes(), "content differs");
    // Also read back through a second backend.
    let o = Peer::new(c, pref).await;
    assert_eq!(o.be.read_text(2_000_000).await.unwrap().text, text);
}

async fn events_flow_while_serving(c: &Compositor, pref: ProtocolPreference) {
    let mut w = Peer::new(c, pref).await;
    let mut o = Peer::new(c, pref).await;
    w.next_sel().await;
    o.next_sel().await;
    let text = "x".repeat(16 << 20);
    w.be.write_text(text, marker(8)).await.unwrap();
    o.sel_where(|s| s.own_marker).await;
    // A reader that takes one byte and then stalls: the serve thread blocks on the full pipe.
    let mut stalled = c
        .cmd("wl-paste")
        .arg("--no-newline")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn wl-paste");
    let mut one = [0u8; 1];
    stalled
        .stdout
        .as_mut()
        .expect("stdout")
        .read_exact(&mut one)
        .expect("first byte");
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The writer's event loop must still answer: commands and events flow.
    assert_eq!(w.be.clear().await, Ok(true));
    o.sel_where(|s| s.mimes.is_empty()).await;
    w.be.write_text("after".into(), marker(9)).await.unwrap();
    o.sel_where(|s| s.own_marker).await;
    assert_eq!(o.be.read_text(64).await.unwrap().text, "after");
    let _ = stalled.kill();
    let _ = stalled.wait();
}

/// SR3-01: a password that replaced the text of the event is read as a password.
async fn read_reports_its_offer(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    let w = Peer::new(c, pref).await;
    p.next_sel().await;
    w.be.write_text("plain".into(), WriteOptions::default())
        .await
        .unwrap();
    // The selection of the previous case may still be the initial one and go away only now.
    p.sel_where(|s| !s.initial && s.text_mime().is_some() && !s.sensitive && !s.own_marker)
        .await;
    assert!(!p.be.read_text(64).await.unwrap().sensitive);
    let opts = WriteOptions {
        marker: Some("TESTORIGIN.20".into()),
        sensitive: true,
    };
    w.be.write_text("hunter2".into(), opts).await.unwrap();
    // Its event waits in the channel while we read.
    tokio::time::timeout(WAIT, async {
        while p.ev.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the backend knows the new offer");
    let r = p.be.read_text(64).await.unwrap();
    assert!(r.text == "hunter2" && r.sensitive && r.own_marker);
    assert!(p.next_sel().await.sensitive);
}

/// 200 changes and a last, sensitive one that nobody takes from the event channel.
async fn overfill(c: &Compositor, pref: ProtocolPreference) {
    let w = Peer::new(c, pref).await;
    for i in 0..200 {
        w.be.write_text(format!("n{i}"), WriteOptions::default())
            .await
            .unwrap();
    }
    let opts = WriteOptions {
        marker: None,
        sensitive: true,
    };
    w.be.write_text("last".into(), opts).await.unwrap();
    std::mem::forget(w); // keeps the selection until the compositor ends
}

/// SR3-06: with a full event channel commands are still answered, and the newest state arrives.
async fn burst_without_draining(c: &Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    overfill(c, pref).await;
    let r = tokio::time::timeout(WAIT, async {
        loop {
            // The last changes may still be on their way.
            match p.be.read_text(64).await {
                Ok(r) if r.text == "last" => return r,
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("reads are answered");
    assert!(r.sensitive);
    assert_eq!(p.ev.len(), p.ev.max_capacity(), "nothing was drained");
    // Not the marked password of the previous case, which may be the initial selection.
    p.sel_where(|s| s.sensitive && !s.own_marker).await;
    p.expect_quiet(200).await;
}

async fn shutdown_drops_selection(c: &Compositor, pref: ProtocolPreference) {
    let mut w = Peer::new(c, pref).await;
    let mut o = Peer::new(c, pref).await;
    w.next_sel().await;
    o.next_sel().await;
    w.be.write_text("bye".into(), marker(10)).await.unwrap();
    o.sel_where(|s| s.own_marker).await;
    w.be.shutdown().await;
    w.be.shutdown().await; // idempotent
    o.sel_where(|s| s.mimes.is_empty()).await;
    // No Lost on a requested shutdown: the channel just closes.
    loop {
        match w.ev.recv().await {
            None => break,
            Some(ClipboardEvent::Lost(_)) => panic!("Lost after shutdown"),
            Some(_) => {}
        }
    }
    assert!(w.be.read_text(8).await.is_err());
    assert!(
        w.be.write_text("x".into(), WriteOptions::default())
            .await
            .is_err()
    );
}

async fn compositor_kill_is_lost(c: &mut Compositor, pref: ProtocolPreference) {
    let mut p = Peer::new(c, pref).await;
    p.next_sel().await;
    p.be.write_text("doomed".into(), marker(11)).await.unwrap();
    // Also with a full event channel: calls fail at once and `Lost` waits for room.
    overfill(c, pref).await;
    c.kill();
    tokio::time::timeout(WAIT, async {
        while !matches!(p.be.read_text(8).await, Err(ClipboardError::Lost(_))) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("calls report the loss");
    let mut lost = None;
    loop {
        match p.next_or_close().await {
            Some(ClipboardEvent::Lost(w)) => lost = Some(w),
            Some(_) => assert!(lost.is_none(), "nothing after Lost"),
            None => break,
        }
    }
    assert!(lost.is_some(), "Lost must be the last event before close");
    assert!(matches!(
        p.be.read_text(8).await,
        Err(ClipboardError::Lost(_))
    ));
    assert!(matches!(p.be.clear().await, Err(ClipboardError::Lost(_))));
}

impl Peer {
    async fn next_or_close(&mut self) -> Option<ClipboardEvent> {
        tokio::time::timeout(WAIT, self.ev.recv())
            .await
            .expect("timed out waiting for Lost/close")
    }
}

/// sway headless: wlr only on 1.10 (Debian 13), ext + wlr from 1.11 (Arch), where `Auto` must
/// pick ext.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sway_auto() {
    suite(Kind::Sway, ProtocolPreference::Auto).await;
}

/// Forcing wlr must work on every sway, also where ext is available too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sway_wlr_forced() {
    suite(Kind::Sway, ProtocolPreference::Wlr).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn niri_ext_preferred() {
    suite(Kind::Niri, ProtocolPreference::Auto).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn niri_wlr_forced() {
    suite(Kind::Niri, ProtocolPreference::Wlr).await;
}

/// `kwin_wayland --virtual` inside `dbus-run-session` (~2 s). Debian 13 has Plasma 6.3 (wlr
/// only); Arch Plasma 6.5+ has ext only. The expectation follows the advertised globals.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kwin_virtual() {
    suite(Kind::Kwin, ProtocolPreference::Auto).await;
}

#[tokio::test]
async fn unsupported_protocol_is_reported() {
    let Some(c) = Compositor::start(Kind::Sway) else {
        return;
    };
    // sway 1.10 has no ext_data_control; newer sway versions do, so only assert on old ones.
    let r = WaylandBackend::connect_to_socket(&c.socket, ProtocolPreference::Ext).await;
    match r {
        Err(e) => assert_eq!(e, ClipboardError::Unsupported),
        Ok(b) => assert_eq!(b.kind(), BackendKind::ExtDataControl),
    }
    assert!(
        WaylandBackend::connect_to_socket(&c.socket, ProtocolPreference::Wlr)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn no_compositor_is_an_error_not_a_hang() {
    let r = WaylandBackend::connect_to_socket(
        std::path::Path::new("/nonexistent/nibble-wayland-0"),
        ProtocolPreference::Auto,
    )
    .await;
    assert!(matches!(r, Err(ClipboardError::Backend(_))));
}

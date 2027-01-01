// SPDX-License-Identifier: GPL-3.0-or-later
//! X11 backend against a private Xvfb with `xclip` as the foreign clipboard client.
#![cfg(feature = "x11")]
#![allow(clippy::print_stdout)]

mod x11_common;
use x11_common as common;

use std::time::{Duration, Instant};

use nibble_clipboard::{
    ClipboardBackend, ClipboardError, ClipboardEvent, MARKER_MIME, SENSITIVE_HINT_MIME,
    SelectionEvent, WriteOptions, X11Backend,
};
use tokio::sync::mpsc::Receiver;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_FROM_PARENT, CURRENT_TIME, NONE};

const T: Duration = Duration::from_secs(5);

macro_rules! xvfb {
    () => {
        match common::Xvfb::start() {
            Some(x) => x,
            None => return,
        }
    };
}

async fn connect(x: &common::Xvfb) -> (X11Backend, Receiver<ClipboardEvent>) {
    let b = X11Backend::connect(Some(&x.display))
        .await
        .expect("connect");
    let rx = b.take_events().expect("events");
    (b, rx)
}

/// Next event, panicking after `T`.
async fn next(rx: &mut Receiver<ClipboardEvent>) -> ClipboardEvent {
    tokio::time::timeout(T, rx.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("event channel closed")
}

/// Next `Selection` event (skipping `Cancelled`), after the `initial` one has been consumed.
async fn next_selection(rx: &mut Receiver<ClipboardEvent>) -> SelectionEvent {
    loop {
        if let ClipboardEvent::Selection(s) = next(rx).await {
            return s;
        }
    }
}

async fn initial(rx: &mut Receiver<ClipboardEvent>) -> SelectionEvent {
    match next(rx).await {
        ClipboardEvent::Selection(s) if s.initial => s,
        other => panic!("first event must be the initial selection, got {other:?}"),
    }
}

async fn no_event(rx: &mut Receiver<ClipboardEvent>, ms: u64) {
    if let Ok(ev) = tokio::time::timeout(Duration::from_millis(ms), rx.recv()).await {
        panic!("unexpected event {ev:?}");
    }
}

fn marker(s: &str) -> WriteOptions {
    WriteOptions {
        marker: Some(s.into()),
        sensitive: false,
    }
}

fn big(n: usize) -> String {
    // Multi-byte characters so a chunk boundary splitting one would show up as invalid UTF-8.
    "aé€x".repeat(n / 7 + 1)
}

#[tokio::test]
async fn initial_event_empty_clipboard() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    let ev = initial(&mut rx).await;
    assert!(ev.mimes.is_empty() && !ev.own_marker && !ev.sensitive);
    no_event(&mut rx, 300).await;
    assert_eq!(b.read_text(100).await, Err(ClipboardError::Empty));
}

#[tokio::test]
async fn initial_event_reports_existing_owner() {
    let x = xvfb!();
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", b"pre-existing");
    std::thread::sleep(Duration::from_millis(400));
    let (b, mut rx) = connect(&x).await;
    let ev = initial(&mut rx).await;
    assert!(ev.mimes.iter().any(|m| m == "UTF8_STRING"), "{ev:?}");
    assert!(!ev.mimes.iter().any(|m| m == "TARGETS"), "{ev:?}");
    assert!(!ev.is_foreign_text_change());
    no_event(&mut rx, 300).await;
    assert_eq!(b.read_text(100).await.unwrap().text, "pre-existing");
}

#[tokio::test]
async fn foreign_copy_event_and_read() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", "héllo €".as_bytes());
    let ev = next_selection(&mut rx).await;
    assert!(ev.is_foreign_text_change(), "{ev:?}");
    assert!(!ev.sensitive && !ev.own_marker);
    assert_eq!(ev.text_mime(), Some("UTF8_STRING"));
    assert_eq!(b.read_text(1000).await.unwrap().text, "héllo €");
    // A second copy is a second event.
    let _c2 = x.xclip_copy("clipboard", "UTF8_STRING", b"second");
    assert!(next_selection(&mut rx).await.is_foreign_text_change());
    assert_eq!(b.read_text(1000).await.unwrap().text, "second");
}

#[tokio::test]
async fn read_failures() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let _c = x.xclip_copy("clipboard", "image/png", b"\x89PNG");
    let ev = next_selection(&mut rx).await;
    assert_eq!(ev.text_mime(), None);
    assert_eq!(b.read_text(100).await, Err(ClipboardError::NoText));
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", &[0xff, 0xfe, 0x41]);
    next_selection(&mut rx).await;
    assert_eq!(b.read_text(100).await, Err(ClipboardError::InvalidUtf8));
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", b"0123456789");
    next_selection(&mut rx).await;
    assert_eq!(
        b.read_text(9).await,
        Err(ClipboardError::TooLarge { max_bytes: 9 })
    );
    assert_eq!(b.read_text(10).await.unwrap().text, "0123456789");
}

#[tokio::test]
async fn sensitive_hint_from_foreign_client_and_second_instance() {
    let x = xvfb!();
    let (_b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let _c = x.xclip_copy("clipboard", SENSITIVE_HINT_MIME, b"secret");
    let ev = next_selection(&mut rx).await;
    assert!(ev.sensitive, "{ev:?}");

    let (w, _wrx) = connect(&x).await;
    w.write_text(
        "hunter2".into(),
        WriteOptions {
            marker: None,
            sensitive: true,
        },
    )
    .await
    .unwrap();
    let ev = next_selection(&mut rx).await;
    assert!(
        ev.sensitive && !ev.own_marker && ev.text_mime().is_some(),
        "{ev:?}"
    );
    assert!(ev.mimes.iter().any(|m| m == SENSITIVE_HINT_MIME));
    // The hint content is served too.
    assert_eq!(
        x.xclip_paste(SENSITIVE_HINT_MIME).as_deref(),
        Some(&b"secret"[..])
    );
}

#[tokio::test]
async fn own_write_is_pasteable_and_marked() {
    let x = xvfb!();
    let (a, mut arx) = connect(&x).await;
    let (b, mut brx) = connect(&x).await;
    initial(&mut arx).await;
    initial(&mut brx).await;

    a.write_text("from nibble ✓".into(), marker("ORIGIN.7"))
        .await
        .unwrap();
    for t in [
        "UTF8_STRING",
        "text/plain;charset=utf-8",
        "text/plain",
        "TEXT",
    ] {
        assert_eq!(
            x.xclip_paste(t).as_deref(),
            Some("from nibble ✓".as_bytes()),
            "target {t}"
        );
    }
    assert_eq!(
        x.xclip_paste(MARKER_MIME).as_deref(),
        Some(&b"ORIGIN.7"[..])
    );
    assert_eq!(x.xclip_paste(SENSITIVE_HINT_MIME), None);
    assert_eq!(x.xclip_paste("image/png"), None);

    let ev = next_selection(&mut arx).await;
    assert!(
        ev.own_marker && !ev.sensitive && !ev.is_foreign_text_change(),
        "{ev:?}"
    );
    let ev = next_selection(&mut brx).await;
    assert!(ev.own_marker, "a second instance sees the marker: {ev:?}");
    assert_eq!(b.read_text(100).await.unwrap().text, "from nibble ✓");

    // Without a marker the write cannot be recognised.
    a.write_text("plain".into(), WriteOptions::default())
        .await
        .unwrap();
    let ev = next_selection(&mut arx).await;
    assert!(!ev.own_marker && ev.text_mime().is_some());
    assert_eq!(x.xclip_paste(MARKER_MIME), None);
}

#[tokio::test]
async fn cancelled_when_another_client_takes_over() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    a.write_text("mine".into(), marker("O.1")).await.unwrap();
    next_selection(&mut rx).await;
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", b"theirs");
    let (mut cancelled, mut sel) = (false, None);
    while !(cancelled && sel.is_some()) {
        match next(&mut rx).await {
            ClipboardEvent::Cancelled => cancelled = true,
            ClipboardEvent::Selection(s) => sel = Some(s),
            other => panic!("{other:?}"),
        }
    }
    assert!(sel.unwrap().is_foreign_text_change());
    assert_eq!(a.read_text(100).await.unwrap().text, "theirs");
    // Our source is gone: clear does nothing and leaves their selection alone.
    assert_eq!(a.clear().await, Ok(false));
    assert_eq!(
        x.xclip_paste("UTF8_STRING").as_deref(),
        Some(&b"theirs"[..])
    );
}

#[tokio::test]
async fn rewrite_replaces_content() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    a.write_text("one".into(), marker("O.1")).await.unwrap();
    a.write_text("two".into(), marker("O.2")).await.unwrap();
    assert_eq!(x.xclip_paste("UTF8_STRING").as_deref(), Some(&b"two"[..]));
    assert_eq!(x.xclip_paste(MARKER_MIME).as_deref(), Some(&b"O.2"[..]));
    // Re-owning with the same window is not a cancellation.
    loop {
        match tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
            Err(_) => break,
            Ok(Some(ClipboardEvent::Selection(_))) => {}
            Ok(other) => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn clear_releases_only_our_ownership() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    assert_eq!(a.clear().await, Ok(false));
    a.write_text("temp".into(), marker("O.1")).await.unwrap();
    next_selection(&mut rx).await;
    assert_eq!(a.clear().await, Ok(true));
    let ev = next_selection(&mut rx).await;
    assert!(ev.mimes.is_empty(), "{ev:?}");
    assert_eq!(x.xclip_paste("UTF8_STRING"), None);
    assert_eq!(a.read_text(10).await, Err(ClipboardError::Empty));
    no_event(&mut rx, 300).await; // our own clear is not a cancellation
    assert_eq!(a.clear().await, Ok(false));
}

#[tokio::test]
async fn primary_is_ignored() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let _c = x.xclip_copy("primary", "UTF8_STRING", b"primary text");
    no_event(&mut rx, 600).await;
    assert_eq!(b.read_text(100).await, Err(ClipboardError::Empty));
}

#[tokio::test]
async fn one_mib_both_ways_and_incr() {
    let x = xvfb!();
    let (a, mut arx) = connect(&x).await;
    let (b, mut brx) = connect(&x).await;
    initial(&mut arx).await;
    initial(&mut brx).await;
    let text = big(1 << 20);
    assert!(text.len() >= 1 << 20);

    // We write 1 MiB (INCR send); xclip and another backend read it back.
    a.write_text(text.clone(), marker("O.1")).await.unwrap();
    assert_eq!(
        x.xclip_paste("UTF8_STRING").as_deref(),
        Some(text.as_bytes())
    );
    assert_eq!(b.read_text(2 << 20).await.unwrap().text, text);
    // The cap is enforced across INCR chunks, both just below and far below the size.
    assert_eq!(
        b.read_text(text.len() - 1).await,
        Err(ClipboardError::TooLarge {
            max_bytes: text.len() - 1
        })
    );
    assert_eq!(
        b.read_text(1000).await,
        Err(ClipboardError::TooLarge { max_bytes: 1000 })
    );
    assert_eq!(b.read_text(text.len()).await.unwrap().text, text);

    // xclip writes 1 MiB; we read it.
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", text.as_bytes());
    while !next_selection(&mut brx).await.is_foreign_text_change() {}
    assert_eq!(b.read_text(2 << 20).await.unwrap().text, text);
    assert_eq!(
        b.read_text(100_000).await,
        Err(ClipboardError::TooLarge { max_bytes: 100_000 })
    );
}

/// A requestor that starts an INCR transfer and then never reads it.
fn stalled_incr_requestor(display: &str, text_len: usize) -> RustConnection {
    let (c, n) = RustConnection::connect(Some(display)).unwrap();
    let root = c.setup().roots[n].root;
    let win = c.generate_id().unwrap();
    c.create_window(
        COPY_FROM_PARENT as u8,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .unwrap();
    let atom = |n: &str| {
        c.intern_atom(false, n.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (clip, utf8, incr, prop) = (
        atom("CLIPBOARD"),
        atom("UTF8_STRING"),
        atom("INCR"),
        atom("STALL_PROP"),
    );
    c.convert_selection(win, clip, utf8, prop, CURRENT_TIME)
        .unwrap();
    c.flush().unwrap();
    loop {
        if let Event::SelectionNotify(_) = c.wait_for_event().unwrap() {
            break;
        }
    }
    let r = c
        .get_property(true, win, prop, AtomEnum::ANY, 0, 8)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(
        r.type_, incr,
        "text of {text_len} bytes must go out via INCR"
    );
    // The property is deleted (INCR starts); the first chunk arrives and is never deleted.
    c.flush().unwrap();
    loop {
        if let Event::PropertyNotify(_) = c.wait_for_event().unwrap() {
            break;
        }
    }
    c
}

#[tokio::test]
async fn event_thread_keeps_running_during_stalled_incr_transfer() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    let (b, _brx) = connect(&x).await;
    initial(&mut rx).await;
    let text = big(2 << 20);
    a.write_text(text.clone(), marker("O.1")).await.unwrap();
    next_selection(&mut rx).await;

    let stalled = stalled_incr_requestor(&x.display, text.len());
    // Another requestor is served in full while the first one hangs mid-transfer.
    let t0 = Instant::now();
    assert_eq!(b.read_text(4 << 20).await.unwrap().text, text);
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    // Small requests still work, and takeover is noticed promptly.
    assert_eq!(
        x.xclip_paste("text/plain").map(|v| v.len()),
        Some(text.len())
    );
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", b"takeover");
    let mut cancelled = false;
    let t0 = Instant::now();
    while !cancelled {
        cancelled = matches!(next(&mut rx).await, ClipboardEvent::Cancelled);
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    drop(stalled);
}

#[tokio::test]
async fn stalled_transfer_expires_with_failed_event() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    a.write_text(big(1 << 20), marker("O.1")).await.unwrap();
    next_selection(&mut rx).await;
    let _stalled = stalled_incr_requestor(&x.display, 1 << 20);
    let ev = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(ClipboardEvent::Failed(m)) = rx.recv().await {
                return m;
            }
        }
    })
    .await
    .expect("the dead requestor must time out");
    assert!(ev.contains("INCR"));
}

#[tokio::test]
async fn x_server_death_is_lost() {
    let mut x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    x.kill();
    match next(&mut rx).await {
        ClipboardEvent::Lost(_) => {}
        other => panic!("{other:?}"),
    }
    assert!(tokio::time::timeout(T, rx.recv()).await.unwrap().is_none());
    assert!(matches!(
        b.read_text(10).await,
        Err(ClipboardError::Lost(_))
    ));
    assert!(matches!(
        b.write_text("x".into(), WriteOptions::default()).await,
        Err(ClipboardError::Lost(_))
    ));
}

#[tokio::test]
async fn shutdown_releases_selection_and_closes_channel() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    a.write_text("bye".into(), marker("O.1")).await.unwrap();
    next_selection(&mut rx).await;
    a.shutdown().await;
    a.shutdown().await;
    assert_eq!(x.xclip_paste("UTF8_STRING"), None);
    // The final events may include the release; then the channel closes without `Lost`.
    loop {
        match tokio::time::timeout(T, rx.recv()).await.expect("closes") {
            None => break,
            Some(ClipboardEvent::Lost(m)) => panic!("lost on requested shutdown: {m}"),
            Some(_) => {}
        }
    }
    assert!(matches!(
        a.read_text(10).await,
        Err(ClipboardError::Lost(_))
    ));
}

/// An owner that offers plain text and, when that is requested, has just become a password: it
/// answers with the password and offers the hint from then on (with a new ownership event).
fn switching_owner(display: &str) {
    let (c, n) = RustConnection::connect(Some(display)).unwrap();
    let root = c.setup().roots[n].root;
    let win = c.generate_id().unwrap();
    c.create_window(
        COPY_FROM_PARENT as u8,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let atom = |n: &str| {
        let r = c.intern_atom(false, n.as_bytes()).unwrap().reply();
        r.unwrap().atom
    };
    let (clip, targets) = (atom("CLIPBOARD"), atom("TARGETS"));
    let (text, hint) = (atom("UTF8_STRING"), atom(SENSITIVE_HINT_MIME));
    c.set_selection_owner(win, clip, CURRENT_TIME).unwrap();
    c.flush().unwrap();
    std::thread::spawn(move || {
        let mut offered = vec![targets, text];
        while let Ok(ev) = c.wait_for_event() {
            let Event::SelectionRequest(r) = ev else {
                continue;
            };
            let (win, prop) = (r.requestor, r.property);
            if r.target == targets {
                c.change_property32(PropMode::REPLACE, win, prop, AtomEnum::ATOM, &offered)
                    .unwrap();
            } else {
                if offered.len() == 2 {
                    offered.push(hint);
                    c.set_selection_owner(r.owner, clip, CURRENT_TIME).unwrap();
                }
                c.change_property8(PropMode::REPLACE, win, prop, text, b"hunter2")
                    .unwrap();
            }
            let ev = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: r.time,
                requestor: win,
                selection: r.selection,
                target: r.target,
                property: prop,
            };
            c.send_event(false, win, EventMask::NO_EVENT, ev).unwrap();
            c.flush().unwrap();
        }
    });
}

/// SR3-01: TARGETS said "plain text", the text that arrived is a password.
#[tokio::test]
async fn change_during_the_read_is_reported() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    switching_owner(&x.display);
    assert!(!next_selection(&mut rx).await.sensitive);
    assert_eq!(b.read_text(100).await, Err(ClipboardError::Changed));
    // The event for the new content follows, and a new read has its facts.
    assert!(next_selection(&mut rx).await.sensitive);
    let r = b.read_text(100).await.unwrap();
    assert!(r.text == "hunter2" && r.sensitive);
}

/// A minimal clipboard manager: owns CLIPBOARD_MANAGER, answers SAVE_TARGETS, and records the
/// target list it was given.
fn fake_manager(display: &str) -> std::sync::mpsc::Receiver<Vec<String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (c, n) = RustConnection::connect(Some(display)).unwrap();
    let root = c.setup().roots[n].root;
    let win = c.generate_id().unwrap();
    c.create_window(
        COPY_FROM_PARENT as u8,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let atom = |n: &str| {
        c.intern_atom(false, n.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let (mgr, save) = (atom("CLIPBOARD_MANAGER"), atom("SAVE_TARGETS"));
    c.set_selection_owner(win, mgr, CURRENT_TIME).unwrap();
    c.flush().unwrap();
    std::thread::spawn(move || {
        while let Ok(ev) = c.wait_for_event() {
            if let Event::SelectionRequest(r) = ev {
                if r.target == save {
                    let list = c
                        .get_property(false, r.requestor, r.property, AtomEnum::ATOM, 0, 64)
                        .unwrap()
                        .reply()
                        .unwrap();
                    let names = list
                        .value32()
                        .into_iter()
                        .flatten()
                        .map(|a| {
                            let r = c.get_atom_name(a).unwrap().reply().unwrap();
                            String::from_utf8(r.name).unwrap()
                        })
                        .collect();
                    let _ = tx.send(names);
                }
                let ev = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: r.time,
                    requestor: r.requestor,
                    selection: r.selection,
                    target: r.target,
                    property: if r.target == save { r.property } else { NONE },
                };
                c.send_event(false, r.requestor, EventMask::NO_EVENT, ev)
                    .unwrap();
                c.flush().unwrap();
            }
        }
    });
    rx
}

#[tokio::test]
async fn shutdown_hands_off_to_clipboard_manager() {
    let x = xvfb!();
    let saved = fake_manager(&x.display);
    let (a, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    a.write_text("keep me".into(), marker("O.1")).await.unwrap();
    let t0 = Instant::now();
    a.shutdown().await;
    assert!(t0.elapsed() < Duration::from_secs(4));
    let targets = saved.recv_timeout(T).expect("SAVE_TARGETS request");
    assert!(targets.iter().any(|t| t == "UTF8_STRING"), "{targets:?}");

    // A sensitive item is never handed to a manager.
    let (s, mut srx) = connect(&x).await;
    initial(&mut srx).await;
    s.write_text(
        "pw".into(),
        WriteOptions {
            marker: None,
            sensitive: true,
        },
    )
    .await
    .unwrap();
    s.shutdown().await;
    assert!(saved.recv_timeout(Duration::from_millis(300)).is_err());
}

#[tokio::test]
async fn concurrent_reads_and_writes_do_not_deadlock() {
    let x = xvfb!();
    let (a, mut rx) = connect(&x).await;
    let (b, _brx) = connect(&x).await;
    initial(&mut rx).await;
    let a = std::sync::Arc::new(a);
    let b = std::sync::Arc::new(b);
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (a, b) = (a.clone(), b.clone());
        tasks.push(tokio::spawn(async move {
            let t = format!("item {i} {}", big(300_000 * (i % 2)));
            a.write_text(t, marker(&format!("O.{i}"))).await.unwrap();
            let _ = b.read_text(1 << 20).await;
        }));
    }
    for t in tasks {
        tokio::time::timeout(Duration::from_secs(20), t)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(
        b.read_text(1 << 20)
            .await
            .unwrap()
            .text
            .starts_with("item ")
    );
}

/// A PNG signature and then bytes that do not repeat at any chunk size.
fn png(len: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend((v.len()..len).map(|i| (i % 251) as u8));
    v
}

#[tokio::test]
async fn images_both_ways_through_incr() {
    const LEN: usize = 20 << 20;
    let data = png(LEN);
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let c = x.xclip_copy("clipboard", "image/png", &data);
    let ev = next_selection(&mut rx).await;
    assert_eq!(ev.image_mime(), Some("image/png"), "{ev:?}");
    let t = Instant::now();
    let got = b.read_image(LEN).await.unwrap();
    println!("read 20 MiB in {:?}", t.elapsed());
    assert!(got.data == data && got.mime == "image/png" && !got.own_marker);
    assert_eq!(
        b.read_image(LEN - 1).await,
        Err(ClipboardError::TooLarge { max_bytes: LEN - 1 })
    );
    drop(c);

    let (w, mut wrx) = connect(&x).await;
    initial(&mut wrx).await;
    w.write_image("image/png", data.clone().into(), marker("ORIGIN.8"))
        .await
        .unwrap();
    let t = Instant::now();
    let pasted = x.xclip_paste("image/png").expect("paste");
    println!("pasted 20 MiB in {:?}", t.elapsed());
    assert!(pasted == data);
    assert_eq!(x.xclip_paste("UTF8_STRING"), None);
    // Another instance reads it, with the marker.
    let got = b.read_image(LEN).await.unwrap();
    assert!(got.data == data && got.own_marker);
}

#[tokio::test]
async fn text_wins_over_an_image() {
    let x = xvfb!();
    let (b, mut rx) = connect(&x).await;
    initial(&mut rx).await;
    let _c = x.xclip_copy("clipboard", "UTF8_STRING", b"text");
    next_selection(&mut rx).await;
    assert_eq!(b.read_image(100).await, Err(ClipboardError::NoImage));
}

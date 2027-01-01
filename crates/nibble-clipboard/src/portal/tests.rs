// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests over a scripted [`PortalApi`]; no D-Bus.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};

use super::api::Started;
use super::*;

type Calls<T> = Mutex<Vec<T>>;
type StartOut = Result<(Started, mpsc::Receiver<PortalSignal>), StartError>;

struct Mock {
    start_delay: Duration,
    start_result: Mutex<Option<StartOut>>,
    tokens_seen: Calls<Option<String>>,
    /// Bytes `selection_read` serves (through a real pipe); `None` -> error.
    read_data: Mutex<Option<Vec<u8>>>,
    /// Keep the write end of the read pipe open and silent (idle timeout).
    read_hang: AtomicBool,
    /// Only the next read is silent.
    read_hang_once: AtomicBool,
    hung_writers: Calls<std::io::PipeWriter>,
    read_mimes: Calls<String>,
    selections: Calls<Vec<String>>,
    /// Readers of the pipes handed out by `selection_write`, by serial.
    write_readers: Mutex<HashMap<u32, std::io::PipeReader>>,
    done: Calls<(u32, bool)>,
    closed: AtomicBool,
    /// `set_selection` never answers.
    set_hangs: AtomicBool,
    /// Sent right before `selection_read` answers: a change that happened before the read.
    signal_on_read: Mutex<Option<(mpsc::Sender<PortalSignal>, PortalSignal)>>,
    /// The screen saver.
    locked: watch::Sender<bool>,
}

impl Mock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            start_delay: Duration::ZERO,
            start_result: Mutex::new(None),
            tokens_seen: Mutex::default(),
            read_data: Mutex::new(None),
            read_hang: AtomicBool::new(false),
            read_hang_once: AtomicBool::new(false),
            hung_writers: Mutex::default(),
            read_mimes: Mutex::default(),
            selections: Mutex::default(),
            write_readers: Mutex::default(),
            done: Mutex::default(),
            closed: AtomicBool::new(false),
            set_hangs: AtomicBool::new(false),
            signal_on_read: Mutex::default(),
            locked: watch::Sender::new(false),
        })
    }

    fn with_start(delay: Duration, res: StartOut) -> Arc<Self> {
        let mut m = Arc::try_unwrap(Self::new()).ok().expect("fresh");
        m.start_delay = delay;
        *m.start_result.get_mut().unwrap() = Some(res);
        Arc::new(m)
    }
}

fn started(token: Option<&str>) -> Started {
    Started {
        restore_token: token.map(str::to_owned),
        clipboard_enabled: true,
    }
}

impl PortalApi for Mock {
    fn start(&self, token: Option<String>) -> BoxFuture<'_, StartOut> {
        Box::pin(async move {
            self.tokens_seen.lock().unwrap().push(token);
            tokio::time::sleep(self.start_delay).await;
            self.start_result
                .lock()
                .unwrap()
                .take()
                .expect("start twice")
        })
    }
    fn selection_read(&self, mime: String) -> BoxFuture<'_, Result<OwnedFd, String>> {
        Box::pin(async move {
            self.read_mimes.lock().unwrap().push(mime);
            let signal = self.signal_on_read.lock().unwrap().take();
            if let Some((tx, s)) = signal {
                tx.send(s).await.unwrap();
            }
            let data = self.read_data.lock().unwrap().clone().ok_or("EAGAIN")?;
            let (r, mut w) = std::io::pipe().unwrap();
            let once = self.read_hang_once.swap(false, Ordering::SeqCst);
            if once || self.read_hang.load(Ordering::SeqCst) {
                self.hung_writers.lock().unwrap().push(w);
            } else {
                std::thread::spawn(move || {
                    let _ = w.write_all(&data);
                });
            }
            Ok(r.into())
        })
    }
    fn set_selection(&self, mimes: Vec<String>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.selections.lock().unwrap().push(mimes);
            if self.set_hangs.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(())
        })
    }
    fn selection_write(&self, serial: u32) -> BoxFuture<'_, Result<OwnedFd, String>> {
        Box::pin(async move {
            let (r, w) = std::io::pipe().unwrap();
            self.write_readers.lock().unwrap().insert(serial, r);
            Ok(w.into())
        })
    }
    fn selection_write_done(&self, serial: u32, ok: bool) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.done.lock().unwrap().push((serial, ok));
            Ok(())
        })
    }
    fn wait_screen(&self, locked: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut now = self.locked.subscribe();
            now.wait_for(|l| *l == locked).await.unwrap();
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.closed.store(true, Ordering::SeqCst) })
    }
}

fn hook() -> (ConsentHook, Arc<Calls<ConsentEvent>>) {
    let log: Arc<Calls<ConsentEvent>> = Arc::default();
    let l = Arc::clone(&log);
    (Arc::new(move |e| l.lock().unwrap().push(e)), log)
}

struct Harness {
    mock: Arc<Mock>,
    be: PortalBackend,
    rx: mpsc::Receiver<ClipboardEvent>,
    sig: mpsc::Sender<PortalSignal>,
}

/// A connected backend. Its initial event is still held back: the first change within the
/// window is taken for it, so tests of later changes read the empty one first.
async fn harness() -> Harness {
    let (sig, sig_rx) = mpsc::channel(16);
    let mock = Mock::with_start(Duration::ZERO, Ok((started(Some("t1")), sig_rx)));
    let (h, _) = hook();
    let be = PortalBackend::connect_with(mock.clone(), Arc::new(MemoryTokenStore::new()), h)
        .await
        .expect("connect");
    let rx = be.take_events().unwrap();
    Harness { mock, be, rx, sig }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

fn change(mimes: &[&str], owner: Option<bool>) -> PortalSignal {
    PortalSignal::OwnerChanged(OwnerChange {
        mimes: strs(mimes),
        session_is_owner: owner,
    })
}

async fn next(rx: &mut mpsc::Receiver<ClipboardEvent>) -> ClipboardEvent {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("event timeout")
        .expect("channel closed")
}

#[tokio::test]
async fn first_connect_requests_and_stores_newest_token() {
    let (sig, sig_rx) = mpsc::channel(4);
    let mock = Mock::with_start(
        Duration::from_millis(10),
        Ok((started(Some("tok-1")), sig_rx)),
    );
    let store = Arc::new(MemoryTokenStore::new());
    let (h, log) = hook();
    let be = PortalBackend::connect_with(mock.clone(), store.clone(), h)
        .await
        .unwrap();
    assert_eq!(*mock.tokens_seen.lock().unwrap(), vec![None]);
    assert_eq!(
        *log.lock().unwrap(),
        vec![ConsentEvent::Requested, ConsentEvent::Granted]
    );
    assert_eq!(store.load().as_deref(), Some("tok-1"));
    drop((be, sig));
}

#[tokio::test]
async fn restore_sends_token_and_replaces_it_without_dialog_events() {
    let (_sig, sig_rx) = mpsc::channel(4);
    let mock = Mock::with_start(
        Duration::from_millis(5),
        Ok((started(Some("tok-2")), sig_rx)),
    );
    let store = Arc::new(MemoryTokenStore::with_token("tok-1"));
    let (h, log) = hook();
    let _be = PortalBackend::connect_with(mock.clone(), store.clone(), h)
        .await
        .unwrap();
    assert_eq!(
        *mock.tokens_seen.lock().unwrap(),
        vec![Some("tok-1".to_owned())]
    );
    assert_eq!(*log.lock().unwrap(), vec![ConsentEvent::Granted]);
    assert_eq!(store.load().as_deref(), Some("tok-2"));
}

#[tokio::test(start_paused = true)]
async fn slow_start_with_token_is_revoked_and_stale_token_replaced() {
    let (_sig, sig_rx) = mpsc::channel(4);
    let mock = Mock::with_start(Duration::from_secs(8), Ok((started(Some("fresh")), sig_rx)));
    let store = Arc::new(MemoryTokenStore::with_token("stale"));
    let (h, log) = hook();
    let _be = PortalBackend::connect_with(mock, store.clone(), h)
        .await
        .unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        vec![ConsentEvent::Revoked, ConsentEvent::Granted]
    );
    assert_eq!(store.load().as_deref(), Some("fresh"));
}

#[tokio::test]
async fn denied_clears_token_and_errors_without_retry() {
    let mock = Mock::with_start(Duration::ZERO, Err(StartError::Denied));
    let store = Arc::new(MemoryTokenStore::with_token("old"));
    let (h, log) = hook();
    let err = PortalBackend::connect_with(mock.clone(), store.clone(), h)
        .await
        .unwrap_err();
    assert!(matches!(err, ClipboardError::Backend(_)));
    assert_eq!(*log.lock().unwrap(), vec![ConsentEvent::Denied]);
    assert_eq!(store.load(), None);
    assert_eq!(mock.tokens_seen.lock().unwrap().len(), 1, "no retry");
}

#[tokio::test]
async fn other_start_failure_keeps_token_and_sends_no_consent_event() {
    let mock = Mock::with_start(Duration::ZERO, Err(StartError::Failed("bus gone".into())));
    let store = Arc::new(MemoryTokenStore::with_token("keep"));
    let (h, log) = hook();
    assert!(
        PortalBackend::connect_with(mock, store.clone(), h)
            .await
            .is_err()
    );
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(store.load().as_deref(), Some("keep"));
}

#[tokio::test]
async fn clipboard_not_enabled_counts_as_denied() {
    let (_sig, sig_rx) = mpsc::channel(1);
    let st = Started {
        restore_token: Some("x".into()),
        clipboard_enabled: false,
    };
    let mock = Mock::with_start(Duration::ZERO, Ok((st, sig_rx)));
    let store = Arc::new(MemoryTokenStore::new());
    let (h, log) = hook();
    assert!(
        PortalBackend::connect_with(mock.clone(), store.clone(), h)
            .await
            .is_err()
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![ConsentEvent::Requested, ConsentEvent::Denied]
    );
    assert_eq!(store.load(), None);
    assert!(mock.closed.load(Ordering::SeqCst));
}

#[test]
fn token_never_in_debug_output() {
    let s = MemoryTokenStore::with_token("super-secret-token");
    assert!(!format!("{s:?}").contains("super-secret"));
}

#[tokio::test]
async fn owner_flag_sets_own_marker_even_without_marker_mime() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.sig
        .send(change(&["text/plain"], Some(true)))
        .await
        .unwrap();
    h.sig
        .send(change(&["text/plain", MARKER_MIME], None))
        .await
        .unwrap();
    h.sig
        .send(change(&["text/plain", SENSITIVE_HINT_MIME], Some(false)))
        .await
        .unwrap();
    let ClipboardEvent::Selection(a) = next(&mut h.rx).await else {
        panic!()
    };
    assert!(a.own_marker && !a.is_foreign_text_change());
    let ClipboardEvent::Selection(b) = next(&mut h.rx).await else {
        panic!()
    };
    assert!(b.own_marker);
    let ClipboardEvent::Selection(c) = next(&mut h.rx).await else {
        panic!()
    };
    assert!(c.sensitive && !c.own_marker);
}

#[tokio::test]
async fn read_text_picks_best_mime_and_decodes() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.sig
        .send(change(
            &["text/plain", "UTF8_STRING", "image/png"],
            Some(false),
        ))
        .await
        .unwrap();
    next(&mut h.rx).await;
    *h.mock.read_data.lock().unwrap() = Some("héllo".as_bytes().to_vec());
    assert_eq!(h.be.read_text(1024).await.unwrap().text, "héllo");
    assert_eq!(*h.mock.read_mimes.lock().unwrap(), vec!["UTF8_STRING"]);
    assert_eq!(
        h.be.read_text(3).await,
        Err(ClipboardError::TooLarge { max_bytes: 3 })
    );
    *h.mock.read_data.lock().unwrap() = Some(vec![0xff]);
    assert_eq!(h.be.read_text(8).await, Err(ClipboardError::InvalidUtf8));
    *h.mock.read_data.lock().unwrap() = Some(vec![]);
    assert_eq!(h.be.read_text(8).await, Err(ClipboardError::Empty));
    *h.mock.read_data.lock().unwrap() = None;
    assert!(matches!(
        h.be.read_text(8).await,
        Err(ClipboardError::Backend(_))
    ));
}

#[tokio::test]
async fn read_text_without_text_mime_is_no_text() {
    let mut h = harness().await;
    assert_eq!(h.be.read_text(8).await, Err(ClipboardError::NoText));
    next(&mut h.rx).await;
    h.sig
        .send(change(&["image/png"], Some(false)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    assert_eq!(h.be.read_text(8).await, Err(ClipboardError::NoText));
}

#[tokio::test(start_paused = true)]
async fn read_text_idle_timeout() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.sig
        .send(change(&["text/plain"], Some(false)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    *h.mock.read_data.lock().unwrap() = Some(b"x".to_vec());
    h.mock.read_hang.store(true, Ordering::SeqCst);
    assert!(matches!(
        h.be.read_text(8).await,
        Err(ClipboardError::Io(_))
    ));
}

// Real time: a paused clock runs ahead of the thread that fills the pipe.
#[tokio::test]
async fn an_image_read_that_gets_nothing_is_tried_once_more() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.sig
        .send(change(&["image/png"], Some(false)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    let png = b"\x89PNG\r\n\x1a\n".to_vec();
    *h.mock.read_data.lock().unwrap() = Some(png.clone());
    h.mock.read_hang_once.store(true, Ordering::SeqCst);
    assert_eq!(h.be.read_image(64).await.unwrap().data, png);
    assert_eq!(h.mock.read_mimes.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn write_text_offers_text_marker_and_hint_and_serves() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.be.write_text(
        "secret text".into(),
        WriteOptions {
            marker: Some("abc.1".into()),
            sensitive: true,
        },
    )
    .await
    .unwrap();
    let mut want = strs(&TEXT_MIMES_WRITE);
    want.push(MARKER_MIME.into());
    want.push(SENSITIVE_HINT_MIME.into());
    assert_eq!(*h.mock.selections.lock().unwrap(), vec![want]);

    for (serial, mime, expect) in [
        (1, "text/plain;charset=utf-8", "secret text"),
        (2, MARKER_MIME, "abc.1"),
        (3, SENSITIVE_HINT_MIME, "secret"),
        (4, "UTF8_STRING", "secret text"),
    ] {
        h.sig
            .send(PortalSignal::Transfer {
                mime: mime.into(),
                serial,
            })
            .await
            .unwrap();
        wait_done(&h.mock, serial).await;
        let mut r = h
            .mock
            .write_readers
            .lock()
            .unwrap()
            .remove(&serial)
            .unwrap();
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        assert_eq!(got, expect);
        assert!(h.mock.done.lock().unwrap().contains(&(serial, true)));
    }
}

async fn wait_done(m: &Mock, serial: u32) {
    for _ in 0..500 {
        if m.done.lock().unwrap().iter().any(|(s, _)| *s == serial) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("transfer {serial} never completed");
}

#[tokio::test]
async fn unknown_mime_and_no_source_get_done_false() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    // no source at all (stale transfer)
    h.sig
        .send(PortalSignal::Transfer {
            mime: "text/plain".into(),
            serial: 9,
        })
        .await
        .unwrap();
    wait_done(&h.mock, 9).await;
    h.be.write_text("a".into(), WriteOptions::default())
        .await
        .unwrap();
    h.sig
        .send(PortalSignal::Transfer {
            mime: "image/png".into(),
            serial: 10,
        })
        .await
        .unwrap();
    wait_done(&h.mock, 10).await;
    let done = h.mock.done.lock().unwrap().clone();
    assert!(done.contains(&(9, false)) && done.contains(&(10, false)));
    assert!(
        h.mock.write_readers.lock().unwrap().is_empty(),
        "no fd requested"
    );
    // both failures are reported, content-free
    for _ in 0..2 {
        let ClipboardEvent::Failed(msg) = next(&mut h.rx).await else {
            panic!()
        };
        assert!(!msg.contains('a') || msg.contains("MIME") || msg.contains("source"));
    }
}

#[tokio::test(start_paused = true)]
async fn serve_bookkeeping_is_bounded_and_times_out() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    let big = "x".repeat(1 << 20); // larger than the pipe buffer: nobody reads, the write stalls
    h.be.write_text(big, WriteOptions::default()).await.unwrap();
    for serial in 0..(MAX_SERVES as u32 + 2) {
        h.sig
            .send(PortalSignal::Transfer {
                mime: "text/plain".into(),
                serial,
            })
            .await
            .unwrap();
    }
    // The two over the limit fail at once while the others still stall.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let early = h.mock.done.lock().unwrap().clone();
    assert_eq!(early.len(), 2, "{early:?}");
    assert!(early.iter().all(|(_, ok)| !ok));
    // After the total timeout the stalled ones are answered with false as well.
    tokio::time::sleep(SERVE_TOTAL_TIMEOUT + Duration::from_secs(1)).await;
    let all = h.mock.done.lock().unwrap().clone();
    assert_eq!(all.len(), MAX_SERVES + 2);
    assert!(all.iter().all(|(_, ok)| !ok));
    // The event loop was never blocked: a new event still comes through.
    h.sig
        .send(change(&["text/plain"], Some(false)))
        .await
        .unwrap();
    loop {
        if let ClipboardEvent::Selection(_) = next(&mut h.rx).await {
            break;
        }
    }
}

#[tokio::test]
async fn cancelled_only_after_our_source_was_confirmed() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.be.write_text("a".into(), WriteOptions::default())
        .await
        .unwrap();
    // stale event about the previous owner before ours was seen: no cancel
    h.sig
        .send(change(&["text/plain"], Some(false)))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut h.rx).await,
        ClipboardEvent::Selection(_)
    ));
    h.sig
        .send(change(&["text/plain"], Some(true)))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut h.rx).await,
        ClipboardEvent::Selection(_)
    ));
    h.sig
        .send(change(&["text/html"], Some(false)))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut h.rx).await,
        ClipboardEvent::Selection(_)
    ));
    assert_eq!(next(&mut h.rx).await, ClipboardEvent::Cancelled);
    // the source is gone: a late transfer is refused
    h.sig
        .send(PortalSignal::Transfer {
            mime: "text/plain".into(),
            serial: 5,
        })
        .await
        .unwrap();
    wait_done(&h.mock, 5).await;
    assert!(h.mock.done.lock().unwrap().contains(&(5, false)));
}

/// The events after `signal` until the channel closes.
async fn ending(h: &mut Harness, signal: PortalSignal) -> Vec<ClipboardEvent> {
    h.sig.send(signal).await.unwrap();
    let mut all = Vec::new();
    while let Some(ev) = timeout(Duration::from_secs(60), h.rx.recv()).await.unwrap() {
        all.push(ev);
    }
    all
}

#[tokio::test(start_paused = true)]
async fn closed_session_without_a_lock_was_stopped_by_the_user() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    assert_eq!(
        ending(&mut h, PortalSignal::Closed).await,
        [ClipboardEvent::Stopped]
    );
    assert!(matches!(
        h.be.read_text(8).await,
        Err(ClipboardError::Lost(_))
    ));
    assert!(matches!(
        h.be.write_text("a".into(), WriteOptions::default()).await,
        Err(ClipboardError::Lost(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn closed_session_with_the_screen_locked_is_a_lock() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.mock.locked.send_replace(true);
    assert_eq!(
        ending(&mut h, PortalSignal::Closed).await,
        [ClipboardEvent::Locked]
    );
}

#[tokio::test(start_paused = true)]
async fn a_lock_reported_after_the_close_is_still_a_lock() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    let mock = Arc::clone(&h.mock);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        mock.locked.send_replace(true);
    });
    assert_eq!(
        ending(&mut h, PortalSignal::Closed).await,
        [ClipboardEvent::Locked]
    );
}

#[tokio::test]
async fn a_portal_that_goes_away_is_a_fault() {
    for signal in [Some(PortalSignal::Gone), None] {
        let mut h = harness().await;
        next(&mut h.rx).await;
        match signal {
            Some(s) => h.sig.send(s).await.unwrap(),
            None => drop(std::mem::replace(&mut h.sig, mpsc::channel(1).0)),
        }
        assert!(matches!(next(&mut h.rx).await, ClipboardEvent::Lost(_)));
        assert!(h.rx.recv().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn connect_waits_for_the_unlock() {
    let (_sig, sig_rx) = mpsc::channel(4);
    let mock = Mock::with_start(Duration::ZERO, Ok((started(Some("t2")), sig_rx)));
    mock.locked.send_replace(true);
    let store = Arc::new(MemoryTokenStore::with_token("t1"));
    let (h, log) = hook();
    let mut connect = Box::pin(PortalBackend::connect_with(mock.clone(), store, h));
    assert!(
        timeout(Duration::from_secs(600), &mut connect)
            .await
            .is_err()
    );
    assert!(mock.tokens_seen.lock().unwrap().is_empty(), "no Start yet");
    mock.locked.send_replace(false);
    connect.await.unwrap();
    assert_eq!(*log.lock().unwrap(), vec![ConsentEvent::Granted]);
}

fn selection(ev: ClipboardEvent) -> SelectionEvent {
    match ev {
        ClipboardEvent::Selection(s) => s,
        e => panic!("{e:?}"),
    }
}

/// Mutter announces the owner that was there before: state, not a copy.
// Real time: the read goes through a pipe and a thread, which a paused clock would outrun.
#[tokio::test]
async fn an_announcement_in_the_window_is_the_initial_event() {
    let mut h = harness().await;
    h.sig.send(change(NORMAL, Some(false))).await.unwrap();
    let t = Instant::now();
    let first = selection(next(&mut h.rx).await);
    assert!(first.initial && first.mimes == strs(NORMAL));
    assert!(t.elapsed() < INITIAL_WINDOW);
    // It can be read, for "send now".
    *h.mock.read_data.lock().unwrap() = Some(b"old".to_vec());
    assert_eq!(h.be.read_text(64).await.unwrap().text, "old");
    // No second initial event, and the next change is a copy.
    tokio::time::sleep(INITIAL_WINDOW * 2).await;
    assert!(h.rx.try_recv().is_err());
    h.sig.send(change(NORMAL, Some(false))).await.unwrap();
    assert!(!selection(next(&mut h.rx).await).initial);
}

#[tokio::test(start_paused = true)]
async fn without_an_announcement_the_initial_event_is_empty_after_the_window() {
    let mut h = harness().await;
    let t = Instant::now();
    let first = selection(next(&mut h.rx).await);
    assert!(first.initial && first.mimes.is_empty() && !first.own_marker && !first.sensitive);
    assert!(t.elapsed() >= INITIAL_WINDOW);
    // A change after the window is a copy, however late.
    h.sig.send(change(NORMAL, Some(false))).await.unwrap();
    assert!(!selection(next(&mut h.rx).await).initial);
    assert!(h.be.take_events().is_none());
}

#[tokio::test(start_paused = true)]
async fn our_own_write_in_the_window_stays_ours() {
    let mut h = harness().await;
    h.be.write_text("a".into(), WriteOptions::default())
        .await
        .unwrap();
    h.sig.send(change(NORMAL, Some(true))).await.unwrap();
    let first = selection(next(&mut h.rx).await);
    assert!(first.initial && first.mimes.is_empty());
    let ours = selection(next(&mut h.rx).await);
    assert!(!ours.initial && ours.own_marker);
}

#[tokio::test(start_paused = true)]
async fn a_close_in_the_window_still_sends_the_initial_event_first() {
    let mut h = harness().await;
    let all = ending(&mut h, PortalSignal::Gone).await;
    assert!(
        matches!(&all[..], [ClipboardEvent::Selection(s), ClipboardEvent::Lost(_)] if s.initial),
        "{all:?}"
    );
}

#[tokio::test]
async fn shutdown_is_quiet_and_idempotent() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    assert_eq!(h.be.kind(), BackendKind::Portal);
    h.be.shutdown().await;
    h.be.shutdown().await;
    assert!(h.mock.closed.load(Ordering::SeqCst));
    assert!(h.rx.recv().await.is_none(), "closes without Lost");
}

/// SR3-01: the list said "plain text", but the password's change was already on its way.
#[tokio::test]
async fn change_during_the_read_is_reported() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    h.sig
        .send(change(&["text/plain"], Some(false)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    *h.mock.read_data.lock().unwrap() = Some(b"hunter2".to_vec());
    let password = change(&["text/plain", SENSITIVE_HINT_MIME], Some(false));
    *h.mock.signal_on_read.lock().unwrap() = Some((h.sig.clone(), password));
    assert_eq!(h.be.read_text(64).await, Err(ClipboardError::Changed));
    let r = h.be.read_text(64).await.unwrap();
    assert!(r.text == "hunter2" && r.sensitive && !r.own_marker);
}

/// The text a reader gets from us for `text/plain`, or `None` if we refuse.
async fn paste(h: &Harness, serial: u32) -> Option<String> {
    let mime = "text/plain".into();
    h.sig
        .send(PortalSignal::Transfer { mime, serial })
        .await
        .unwrap();
    wait_done(&h.mock, serial).await;
    let mut r = h.mock.write_readers.lock().unwrap().remove(&serial)?;
    let mut got = String::new();
    r.read_to_string(&mut got).unwrap();
    Some(got)
}

/// SR3-05: clear replaces our item with an empty text, and only our item.
#[tokio::test]
async fn clear_replaces_our_text_with_an_empty_one() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    assert_eq!(h.be.clear().await, Ok(false), "nothing of ours");
    let opts = WriteOptions {
        marker: Some("abc.1".into()),
        sensitive: true,
    };
    h.be.write_text("hunter2".into(), opts.clone())
        .await
        .unwrap();
    h.sig
        .send(change(&["text/plain"], Some(true)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    // Our own text comes from memory: the portal must not be asked for it.
    let r = h.be.read_text(64).await.unwrap();
    assert!(r.text == "hunter2" && r.own_marker && r.sensitive);
    assert_eq!(paste(&h, 1).await.as_deref(), Some("hunter2"));

    assert_eq!(h.be.clear().await, Ok(true));
    let mut want = strs(&TEXT_MIMES_WRITE);
    want.push(MARKER_MIME.into());
    assert_eq!(h.mock.selections.lock().unwrap().last(), Some(&want));
    assert_eq!(paste(&h, 2).await.as_deref(), Some(""));
    assert_eq!(h.be.read_text(64).await, Err(ClipboardError::Empty));
    assert!(h.mock.read_mimes.lock().unwrap().is_empty());

    // Someone else's copy is left alone.
    h.be.write_text("again".into(), opts).await.unwrap();
    h.sig
        .send(change(&["text/plain"], Some(true)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    h.sig
        .send(change(&["text/plain"], Some(false)))
        .await
        .unwrap();
    next(&mut h.rx).await;
    let before = h.mock.selections.lock().unwrap().len();
    assert_eq!(h.be.clear().await, Ok(false));
    assert_eq!(h.mock.selections.lock().unwrap().len(), before);
}

/// SR3-06: signals are taken while nobody drains the events; the newest state and `Lost` arrive.
#[tokio::test]
async fn full_event_channel_does_not_block_the_signals() {
    let mut h = harness().await;
    for _ in 0..200 {
        let s = change(&["text/plain"], Some(false));
        timeout(Duration::from_secs(5), h.sig.send(s))
            .await
            .expect("signals are drained")
            .unwrap();
    }
    let last = change(&["text/plain", SENSITIVE_HINT_MIME], Some(false));
    h.sig.send(last).await.unwrap();
    h.sig.send(PortalSignal::Gone).await.unwrap();
    let mut all = Vec::new();
    while let Some(ev) = timeout(Duration::from_secs(5), h.rx.recv()).await.unwrap() {
        all.push(ev);
    }
    assert!(matches!(all.pop(), Some(ClipboardEvent::Lost(_))));
    assert!(matches!(all.pop(), Some(ClipboardEvent::Selection(s)) if s.sensitive));
}

const UTF8: &[&str] = &[TEXT_UTF8_MIME];
const PLAIN: &[&str] = &["text/plain"];
const NORMAL: &[&str] = &[TEXT_UTF8_MIME, "text/plain"];
const PASSWORD: &[&str] = &[TEXT_UTF8_MIME, SENSITIVE_HINT_MIME];

/// Sends one change; `sensitive` of its event and of a read, which must agree if there is text.
async fn offered(h: &mut Harness, mimes: &[&str], owner: bool) -> bool {
    h.sig.send(change(mimes, Some(owner))).await.unwrap();
    let ev = loop {
        if let ClipboardEvent::Selection(s) = next(&mut h.rx).await {
            break s;
        }
    };
    if ev.text_mime().is_some() && !owner {
        let r = h.be.read_text(64).await.unwrap();
        assert_eq!(r.sensitive, ev.sensitive, "{mimes:?}");
    }
    ev.sensitive
}

/// SR3-10: Mutter offers a password again without its hint when the owner goes away.
#[tokio::test]
async fn mutters_copy_of_a_password_is_sensitive() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    *h.mock.read_data.lock().unwrap() = Some(b"hunter2".to_vec());
    // Nothing seen yet: unknown origin.
    assert!(offered(&mut h, UTF8, false).await);
    for copy in [UTF8, PLAIN] {
        // A text without the hint: its copy is normal.
        assert!(!offered(&mut h, NORMAL, false).await);
        assert!(!offered(&mut h, &[], false).await);
        assert!(!offered(&mut h, copy, false).await);
        // A password: its copy is one too, also when it comes again.
        assert!(offered(&mut h, PASSWORD, false).await);
        for _ in 0..2 {
            assert!(!offered(&mut h, &[], false).await);
            assert!(offered(&mut h, copy, false).await);
        }
        // An image does not make a later copy safe.
        assert!(!offered(&mut h, &["image/png"], false).await);
        assert!(offered(&mut h, copy, false).await);
    }
}

#[tokio::test]
async fn mutters_copy_of_our_own_item_follows_its_hint() {
    let mut h = harness().await;
    next(&mut h.rx).await;
    *h.mock.read_data.lock().unwrap() = Some(b"x".to_vec());
    for sensitive in [false, true, false] {
        let opts = WriteOptions {
            marker: None,
            sensitive,
        };
        h.be.write_text("x".into(), opts).await.unwrap();
        // GNOME may report a shortened list for our own source.
        offered(&mut h, NORMAL, true).await;
        assert!(!offered(&mut h, &[], false).await);
        assert_eq!(offered(&mut h, UTF8, false).await, sensitive);
    }
}

/// Mutter keeps the last text after the session, so a password is emptied first, and only that.
#[tokio::test(start_paused = true)]
async fn shutdown_empties_a_password_of_ours() {
    for (sensitive, hangs) in [(true, false), (true, true), (false, false)] {
        let h = harness().await;
        let opts = WriteOptions {
            marker: Some("abc.1".into()),
            sensitive,
        };
        h.be.write_text("hunter2".into(), opts).await.unwrap();
        h.mock.set_hangs.store(hangs, Ordering::SeqCst);
        let t = Instant::now();
        h.be.shutdown().await;
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(h.mock.closed.load(Ordering::SeqCst));
        let sel = h.mock.selections.lock().unwrap().clone();
        assert_eq!(sel.len(), if sensitive { 2 } else { 1 });
        if sensitive {
            assert!(!mime::is_sensitive(&sel[1]) && mime::has_marker(&sel[1]));
        }
    }
}

#[tokio::test]
async fn an_image_is_written_and_served_under_its_one_type() {
    let h = harness().await;
    let data: Arc<[u8]> = Arc::from(&b"\x89PNG\r\n\x1a\nimage"[..]);
    h.be.write_image("image/png", data.clone(), WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        h.mock.selections.lock().unwrap().last().unwrap(),
        &strs(&["image/png"])
    );
    let got = h.be.read_image(100).await.unwrap();
    assert!(got.data[..] == data[..] && got.own_marker);
    assert_eq!(h.be.read_text(100).await, Err(ClipboardError::NoText));
    h.sig
        .send(PortalSignal::Transfer {
            mime: "image/png".into(),
            serial: 1,
        })
        .await
        .unwrap();
    wait_done(&h.mock, 1).await;
    let mut r = h.mock.write_readers.lock().unwrap().remove(&1).unwrap();
    let mut out = Vec::new();
    r.read_to_end(&mut out).unwrap();
    assert_eq!(out, data[..]);
}

/// Mutter keeps an image too and offers it without the hint.
#[tokio::test]
async fn a_single_image_type_after_a_hinted_image_is_sensitive() {
    let mut h = harness().await;
    assert!(matches!(
        next(&mut h.rx).await,
        ClipboardEvent::Selection(s) if s.initial
    ));
    // A screenshot tool offers one type; nothing was hinted.
    assert!(!offered(&mut h, &["image/png"], false).await);
    assert!(offered(&mut h, &["image/png", SENSITIVE_HINT_MIME], false).await);
    assert!(offered(&mut h, &["image/png"], false).await);
    assert!(!offered(&mut h, &["image/png", "text/html"], false).await);
    assert!(!offered(&mut h, &["image/png"], false).await);
}

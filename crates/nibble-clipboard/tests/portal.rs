// SPDX-License-Identifier: GPL-3.0-or-later
//! Portal backend against a headless GNOME Shell. `#[ignore]`: run it with
//! `tests/portal-headless/run.sh`, which starts the shell and provides the environment this test
//! reads (`NIBBLE_PORTAL_*`); the test itself clicks the consent dialog through AT-SPI.
#![cfg(feature = "portal")]
#![allow(clippy::print_stdout)]

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nibble_clipboard::{
    ClipboardBackend, ClipboardError, ClipboardEvent, ConsentEvent, MARKER_MIME, PortalBackend,
    ReadText, RestoreTokenStore, SENSITIVE_HINT_MIME, SelectionEvent, WriteOptions,
};
use tokio::sync::mpsc::Receiver;

fn env(name: &str) -> String {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} not set: run tests/portal-headless/run.sh"))
}

struct FileStore(std::path::PathBuf);

impl RestoreTokenStore for FileStore {
    fn load(&self) -> Option<String> {
        std::fs::read_to_string(&self.0)
            .ok()
            .filter(|s| !s.is_empty())
    }
    fn store(&self, token: &str) {
        std::fs::write(&self.0, token).unwrap();
    }
    fn clear(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn next(rx: &mut Receiver<ClipboardEvent>) -> ClipboardEvent {
    tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("channel closed")
}

/// Next non-initial, non-own `Selection` that has text.
async fn next_foreign(rx: &mut Receiver<ClipboardEvent>) -> SelectionEvent {
    loop {
        if let ClipboardEvent::Selection(s) = next(rx).await {
            println!(
                "  event: initial={} own={} mimes={:?}",
                s.initial, s.own_marker, s.mimes
            );
            if s.is_foreign_text_change() {
                return s;
            }
        }
    }
}

/// Reads after each foreign text event until the text equals `want`. GNOME emits stale events
/// (ADR 0004: an owner that exits yields an empty one and one repeating the previous text), so a
/// single event proves nothing; the daemon de-duplicates by hash for the same reason.
async fn expect_text(be: &PortalBackend, rx: &mut Receiver<ClipboardEvent>, want: &str) {
    for _ in 0..6 {
        next_foreign(rx).await;
        match be.read_text(1024).await {
            Ok(t) if t.text == want => return,
            other => println!(
                "  stale or failed read, waiting on ({:?})",
                other.map(|t| t.text.len())
            ),
        }
    }
    panic!("never saw the expected text");
}

fn x_cmd(prog: &str) -> Command {
    let mut c = Command::new(prog);
    c.env("DISPLAY", env("NIBBLE_PORTAL_X_DISPLAY"))
        .env("XAUTHORITY", env("NIBBLE_PORTAL_X_AUTH"));
    c
}

async fn connect(
    store: &Arc<FileStore>,
    log: &Arc<Mutex<Vec<ConsentEvent>>>,
) -> (PortalBackend, Receiver<ClipboardEvent>, Duration) {
    let l = Arc::clone(log);
    let t = Instant::now();
    let store: Arc<dyn RestoreTokenStore> = store.clone();
    let be = PortalBackend::connect(store, Arc::new(move |e| l.lock().unwrap().push(e)))
        .await
        .expect("connect");
    let took = t.elapsed();
    let mut rx = be.take_events().unwrap();
    match next(&mut rx).await {
        ClipboardEvent::Selection(s) => assert!(s.initial, "{s:?}"),
        e => panic!("first event must be the initial one: {e:?}"),
    }
    (be, rx, took)
}

/// Waits for the event about our own source, which carries the marker MIME.
async fn own_event(rx: &mut Receiver<ClipboardEvent>) {
    loop {
        if let ClipboardEvent::Selection(s) = next(rx).await {
            println!("  own event: own={} mimes={:?}", s.own_marker, s.mimes);
            if s.own_marker {
                assert!(s.mimes.iter().any(|m| m == MARKER_MIME));
                return;
            }
        }
    }
}

/// Clicks the consent dialog through AT-SPI after a few seconds.
fn click_dialog(scripts: &str) -> std::thread::JoinHandle<()> {
    let script = format!("{scripts}/dialog.py");
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        let out = Command::new("python3")
            .args([&script, "click", "Allow Remote Interaction", "Share"])
            .output()
            .expect("dialog.py");
        println!("dialog: {}", String::from_utf8_lossy(&out.stdout).trim());
    })
}

/// What an XWayland client would paste.
fn x_paste() -> String {
    let out = x_cmd("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the headless GNOME session of tests/portal-headless/run.sh"]
async fn portal_roundtrip_in_headless_gnome() {
    let scripts = env("NIBBLE_PORTAL_SCRIPTS");
    let store = Arc::new(FileStore(env("NIBBLE_PORTAL_TOKEN_FILE").into()));
    let log = Arc::new(Mutex::new(Vec::new()));

    // 1. First connect: the dialog is clicked through AT-SPI after a few seconds.
    let clicker = click_dialog(&scripts);
    let (be, mut rx, took) = connect(&store, &log).await;
    clicker.join().unwrap();
    println!(
        "first connect took {took:?}, consent events {:?}",
        log.lock().unwrap()
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![ConsentEvent::Requested, ConsentEvent::Granted]
    );
    assert!(store.load().is_some(), "token stored after Start");

    // 2. A keyboard for the headless seat (focus), then a Wayland-native source (GTK4).
    let mut vkbd = Command::new("python3")
        .args([&format!("{scripts}/vkbd.py"), "90", "3"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut gtk = Command::new("python3")
        .args([
            &format!("{scripts}/gtk-source.py"),
            "nibble-native-text",
            "12",
            "6",
        ])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    expect_text(&be, &mut rx, "nibble-native-text").await;
    let _ = gtk.kill();
    let _ = gtk.wait();
    // Mutter takes the text over now; a copy made before that is done would lose against it.
    next_foreign(&mut rx).await;

    // 3. An XWayland source (xclip).
    let mut xclip = x_cmd("xclip")
        .args(["-selection", "clipboard", "-i", "-quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        xclip
            .stdin
            .take()
            .unwrap()
            .write_all(b"nibble-xwayland-text")
            .unwrap();
    }
    expect_text(&be, &mut rx, "nibble-xwayland-text").await;
    assert_eq!(
        be.read_text(5).await,
        Err(ClipboardError::TooLarge { max_bytes: 5 })
    );
    let _ = xclip.kill();
    let _ = xclip.wait();
    next_foreign(&mut rx).await;

    // 4. Our write, read by an XWayland client and by a GTK4 client.
    be.write_text(
        "nibble-written-by-us".into(),
        WriteOptions {
            marker: Some("test.1".into()),
            sensitive: false,
        },
    )
    .await
    .unwrap();
    own_event(&mut rx).await;
    assert_eq!(x_paste(), "nibble-written-by-us");
    let st = Command::new("python3")
        .args([&env("NIBBLE_PORTAL_READER"), "nibble-written-by-us", "2"])
        .stdout(Stdio::inherit())
        .status()
        .unwrap();
    assert!(st.success(), "GTK reader did not get our text");
    let _ = vkbd.kill();
    let _ = vkbd.wait();

    // 5. Restore without a dialog.
    be.shutdown().await;
    drop(be);
    log.lock().unwrap().clear();
    let (be2, _rx2, took2) = connect(&store, &log).await;
    println!(
        "restore took {took2:?}, consent events {:?}",
        log.lock().unwrap()
    );
    assert_eq!(*log.lock().unwrap(), vec![ConsentEvent::Granted]);
    assert!(
        took2 < Duration::from_millis(1500),
        "restore must not show a dialog"
    );
    be2.shutdown().await;
}

/// SR3-05. Mutter keeps a copy of every text and takes over with it when the owner goes away, so
/// the paste must be checked, also after the session ended.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the headless GNOME session of tests/portal-headless/run.sh"]
async fn portal_clear_removes_our_text_in_headless_gnome() {
    let store = Arc::new(FileStore(env("NIBBLE_PORTAL_TOKEN_FILE").into()));
    let clicker = click_dialog(&env("NIBBLE_PORTAL_SCRIPTS"));
    let (be, mut rx, _) = connect(&store, &Arc::default()).await;
    clicker.join().unwrap();
    assert_eq!(be.clear().await, Ok(false), "nothing of ours yet");

    let opts = WriteOptions {
        marker: Some("test.1".into()),
        sensitive: true,
    };
    be.write_text("nibble-password".into(), opts).await.unwrap();
    own_event(&mut rx).await;
    assert_eq!(x_paste(), "nibble-password");
    // The daemon reads before it clears. (The real SelectionRead of our own selection crashes
    // xdg-desktop-portal-gnome 48.)
    let r = be.read_text(100).await.unwrap();
    assert!(r.text == "nibble-password" && r.own_marker && r.sensitive);

    assert_eq!(be.clear().await, Ok(true));
    own_event(&mut rx).await;
    assert_eq!(x_paste(), "");
    // Nothing brings the text back: no later event, no restore by Mutter's clipboard manager.
    let more = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
    assert!(more.is_err(), "unexpected event: {more:?}");
    assert_eq!(x_paste(), "");
    assert_eq!(be.read_text(100).await, Err(ClipboardError::Empty));
    be.shutdown().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(x_paste(), "");
}

/// An image from an XWayland owner, Mutter's copy of it, and our own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the headless GNOME session of tests/portal-headless/run.sh"]
async fn portal_image_roundtrip_in_headless_gnome() {
    const LEN: usize = 20 << 20;
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.extend((data.len()..LEN).map(|i| (i % 251) as u8));
    let store = Arc::new(FileStore(env("NIBBLE_PORTAL_TOKEN_FILE").into()));
    let clicker = click_dialog(&env("NIBBLE_PORTAL_SCRIPTS"));
    let (be, mut rx, _) = connect(&store, &Arc::default()).await;
    clicker.join().unwrap();

    let mut xclip = x_cmd("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i", "-quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        xclip.stdin.take().unwrap().write_all(&data).unwrap();
    }
    let ev = next_image(&mut rx).await;
    assert_eq!(ev.image_mime(), Some("image/png"), "{ev:?}");
    let t = Instant::now();
    let got = be.read_image(LEN).await.unwrap();
    println!("read 20 MiB in {:?}", t.elapsed());
    assert!(got.data == data && !got.own_marker && !got.sensitive);
    let _ = xclip.kill();
    let _ = xclip.wait();

    let opts = WriteOptions {
        marker: Some("test.1".into()),
        sensitive: false,
    };
    be.write_image("image/png", data.clone().into(), opts)
        .await
        .unwrap();
    own_event(&mut rx).await;
    let t = Instant::now();
    let out = x_cmd("xclip")
        .args(["-selection", "clipboard", "-o", "-t", "image/png"])
        .output()
        .unwrap();
    println!("pasted 20 MiB in {:?}", t.elapsed());
    assert!(out.stdout == data);
    be.shutdown().await;
}

/// The next foreign `Selection` that has an image.
async fn next_image(rx: &mut Receiver<ClipboardEvent>) -> SelectionEvent {
    loop {
        if let ClipboardEvent::Selection(s) = next(rx).await {
            println!("  event: own={} mimes={:?}", s.own_marker, s.mimes);
            if !s.initial && !s.own_marker && s.image_mime().is_some() {
                return s;
            }
        }
    }
}

const UTF8: &str = "text/plain;charset=utf-8";
const PLAIN: &str = "text/plain";

/// An owner that offers `text` as `mimes` and then clears the clipboard or exits (`end`). Returns
/// the events of its offer and of Mutter's copy, and a read of the copy.
async fn offered_and_gone(
    be: &PortalBackend,
    rx: &mut Receiver<ClipboardEvent>,
    wayland: bool,
    end: &str,
    text: &str,
    mimes: &[&str],
) -> (Vec<SelectionEvent>, Result<ReadText, ClipboardError>) {
    let mut focus = wayland.then(|| {
        Command::new("python3")
            .args([
                &format!("{}/vkbd.py", env("NIBBLE_PORTAL_SCRIPTS")),
                "14",
                "3",
            ])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    });
    let mut c = x_cmd("python3");
    c.arg(env("NIBBLE_PORTAL_OFFER"))
        .args([text, if wayland { "6" } else { "1" }, end])
        .args(mimes);
    if !wayland {
        c.env("GDK_BACKEND", "x11");
    }
    let mut owner = c.spawn().unwrap();
    println!("owner: wayland={wayland} {end} {mimes:?}");
    let seen = vec![next_foreign(rx).await, next_foreign(rx).await];
    assert_eq!(seen[1].mimes.len(), 1, "Mutter's copy has one type");
    let read = be.read_text(100).await;
    assert!(owner.wait().unwrap().success());
    if let Some(v) = &mut focus {
        let _ = v.kill();
        let _ = v.wait();
    }
    (seen, read)
}

/// SR3-10: a password comes back from Mutter without its hint and is still one.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the headless GNOME session of tests/portal-headless/run.sh"]
async fn portal_password_copy_stays_sensitive_in_headless_gnome() {
    let store = Arc::new(FileStore(env("NIBBLE_PORTAL_TOKEN_FILE").into()));
    let clicker = click_dialog(&env("NIBBLE_PORTAL_SCRIPTS"));
    let (be, mut rx, _) = connect(&store, &Arc::default()).await;
    clicker.join().unwrap();

    // Wayland once and first: only the first window gets the focus reliably. Clearing from X11 brings
    // nothing back.
    for (wayland, end, mimes, copy, sensitive) in [
        (
            true,
            "clear",
            &[UTF8, PLAIN, SENSITIVE_HINT_MIME][..],
            UTF8,
            true,
        ),
        (false, "exit", &[UTF8, PLAIN], UTF8, false),
        (
            false,
            "exit",
            &[UTF8, PLAIN, SENSITIVE_HINT_MIME],
            UTF8,
            true,
        ),
        (false, "exit", &[PLAIN], PLAIN, false),
        (false, "exit", &[PLAIN, SENSITIVE_HINT_MIME], PLAIN, true),
    ] {
        let (seen, r) = offered_and_gone(&be, &mut rx, wayland, end, "nibble-secret", mimes).await;
        assert_eq!(seen[0].sensitive, sensitive);
        assert_eq!(seen[1].mimes, [copy]);
        assert_eq!(seen[1].sensitive, sensitive, "the event of the copy");
        // GTK clears twice, and the second time takes Mutter's copy away, often during the read.
        let r = match r {
            Err(e) if end == "clear" => {
                println!("  read after the clear: {e}");
                continue;
            }
            r => r.unwrap(),
        };
        assert_eq!(r.text, "nibble-secret", "Mutter brought it back");
        assert_eq!(r.sensitive, sensitive, "the read of the copy");
    }

    // An image replaces Mutter's copy of the password; the password does not come back.
    let mut xclip = x_cmd("xclip")
        .args(["-selection", "clipboard", "-t", "image/png", "-i", "-quiet"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let _ = xclip.kill();
    let _ = xclip.wait();
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
        println!("  after the image: {ev:?}");
        if let ClipboardEvent::Selection(s) = ev {
            assert_eq!(s.text_mime(), None);
        }
    }
    assert_eq!(x_paste(), "");

    // Our own password goes with the session.
    let opts = WriteOptions {
        marker: Some("test.1".into()),
        sensitive: true,
    };
    be.write_text("nibble-password".into(), opts).await.unwrap();
    own_event(&mut rx).await;
    assert_eq!(x_paste(), "nibble-password");
    be.shutdown().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(x_paste(), "");
}

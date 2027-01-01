// SPDX-License-Identifier: GPL-3.0-or-later
//! Copies that wait (`Receive` = `ask`) and sending by hand, between two daemons over D-Bus, with
//! a stand-in for the desktop's notifications on the private bus of the receiver.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::desktop::{Desktop, Shown, api, nibbled};
use common::{Bus, Counting, SeqConnector, WAIT, loopback, until};
use nibble_clipboard::FakeBackend;
use nibble_daemon::daemon::{self, Options};
use nibble_daemon::dto::{DiagnosticsDto, PeerDto, WaitingDto};
use zbus::{Connection, Proxy, Variant, interface};

/// The window, as far as a click on a notification needs it.
#[derive(Default, Clone)]
struct Gui(Arc<Mutex<u32>>);

#[interface(name = "org.freedesktop.Application")]
impl Gui {
    fn activate(&self, _platform_data: HashMap<String, zbus::OwnedVariant>) {
        *self.0.lock().unwrap() += 1;
    }
}

async fn waiting(p: &Proxy<'_>) -> Vec<WaitingDto> {
    p.call("WaitingClips", &()).await.unwrap()
}

/// The one copy that waits, once it is another one than `not`.
async fn next_waiting(p: &Proxy<'_>, not: &str) -> WaitingDto {
    for _ in 0..(WAIT.as_millis() / 50) {
        if let [one] = waiting(p).await.as_slice()
            && one.id != not
        {
            return one.clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing waits");
}

async fn counter(p: &Proxy<'_>, name: &str) -> u64 {
    let d: DiagnosticsDto = p.call("Diagnostics", &()).await.unwrap();
    d.clipboard[name]
}

async fn offers_received(p: &Proxy<'_>) -> u64 {
    let d: DiagnosticsDto = p.call("Diagnostics", &()).await.unwrap();
    d.peer_counters
        .iter()
        .map(|c| c.counters["OffersReceived"])
        .sum()
}

async fn peer(p: &Proxy<'_>) -> Option<PeerDto> {
    let list: Vec<PeerDto> = p.call("Peers", &()).await.unwrap();
    list.into_iter().next()
}

async fn connected(p: &Proxy<'_>) -> String {
    for _ in 0..(WAIT.as_millis() / 50) {
        if let Some(d) = peer(p).await.filter(|d| d.state == "connected") {
            return d.id;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not connected");
}

async fn grant(p: &Proxy<'_>, id: &str, key: &str, value: Variant<'_>) {
    let change = HashMap::from([(key, value)]);
    let () = p.call("SetPeerGrants", &(id, change)).await.unwrap();
}

async fn setting(p: &Proxy<'_>, key: &str, value: bool) {
    let change = HashMap::from([(key, Variant::from(value))]);
    let () = p.call("SetSettings", &(change,)).await.unwrap();
}

fn error(e: zbus::Error) -> String {
    let zbus::Error::MethodError(name, ..) = e else {
        panic!("{e}");
    };
    name.replace("io.github.mrgryzon.Nibble.Error.", "")
}

/// Press a button of notification `id` until nothing waits: the daemon may not listen yet.
async fn press_until_gone(p: &Proxy<'_>, c: &Connection, id: u32, action: &str) {
    for _ in 0..50 {
        Desktop::invoke(c, id, action).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if waiting(p).await.is_empty() {
            return;
        }
    }
    panic!("the button did nothing");
}

/// The number of the notification that is the `n`th, once it is there.
async fn shown(desktop: &Desktop, n: usize) -> (u32, Shown) {
    let shown = desktop.wait(n).await;
    (u32::try_from(n).unwrap(), shown)
}

async fn closed(desktop: &Desktop, id: u32) {
    assert!(
        until(WAIT, || desktop.closed.lock().unwrap().contains(&id)).await,
        "notification {id} is taken away"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_waits_for_the_user_and_its_notification_follows_it() {
    let (Some(bus_a), Some(bus_b)) = (Bus::isolated(), Bus::isolated()) else {
        return;
    };
    let t = tempfile::tempdir().unwrap();
    let (desktop, dc) = Desktop::on(&bus_b).await;
    let gui = Gui::default();
    let _gui = zbus::connection::Builder::address(bus_b.address.as_str())
        .serve_at("/io/github/mrgryzon/Nibble", gui.clone())
        .name("io.github.mrgryzon.Nibble")
        .build()
        .await
        .unwrap();
    let clipboard = Counting::new(FakeBackend::new());
    let a = daemon::start(
        Options {
            no_dbus: false,
            session_bus_address: Some(bus_a.address.clone()),
            ..loopback(&t.path().join("a"), "a")
        },
        Some(SeqConnector::one(&clipboard)),
    )
    .await
    .unwrap();
    let _b = nibbled(&bus_b, &t.path().join("b"));
    let (pa, pb) = (api(&bus_a).await, api(&bus_b).await);
    let changes = {
        use futures_util::StreamExt;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (s, p) = (seen.clone(), pb.clone());
        let mut signals = p.receive_signal("WaitingClipsChanged").await.unwrap();
        tokio::spawn(async move {
            while let Some(m) = signals.next().await {
                s.lock().unwrap().push(m.body().len());
            }
        });
        seen
    };

    let (link, _): (String, u32) = pb.call("OpenPairingWindow", &()).await.unwrap();
    let _: u64 = pa.call("PairFromLink", &(link.as_str(),)).await.unwrap();
    let (b_id, a_id) = (connected(&pa).await, connected(&pb).await);
    let (_, paired) = shown(&desktop, 1).await;
    assert_eq!(paired.summary, "Paired");
    grant(&pb, &a_id, "Receive", Variant::from("ask")).await;

    // It waits; the clipboard is untouched.
    let text = "first words\n\tsecond <line>";
    clipboard.fake.simulate_foreign_copy(text);
    let first = next_waiting(&pb, "").await;
    assert_eq!(
        (first.peer.as_str(), first.kind.as_str(), first.sensitive),
        (a_id.as_str(), "text", false)
    );
    assert_eq!(first.size, Some(text.len() as u64));
    assert!(first.arrived > 0);
    let (n1, note) = shown(&desktop, 2).await;
    assert_eq!(note.summary, "Text from a");
    assert_eq!(note.body, "first words second \u{2039}line\u{203a}");
    assert_eq!(
        note.actions,
        ["default", "Open", "0", "Copy", "1", "Discard"]
    );
    let got: String = pb
        .call("WaitingClipText", &(first.id.as_str(),))
        .await
        .unwrap();
    assert_eq!(got, text);
    let e = pb
        .call::<_, _, Vec<u8>>("WaitingClipImage", &(first.id.as_str(),))
        .await
        .unwrap_err();
    assert_eq!(error(e), "InvalidArgument");
    assert_eq!(counter(&pb, "Applied").await, 0);
    assert!(until(WAIT, || !changes.lock().unwrap().is_empty()).await);
    assert!(
        changes.lock().unwrap().iter().all(|&len| len == 0),
        "the signal carries nothing"
    );

    // A newer one replaces it, and so does its notification. The old ID does nothing.
    clipboard.fake.simulate_foreign_copy("the newer one");
    let second = next_waiting(&pb, &first.id).await;
    closed(&desktop, n1).await;
    let (n2, note) = shown(&desktop, 3).await;
    assert_eq!(note.body, "the newer one");
    for method in ["TakeClip", "DiscardClip"] {
        let e = pb
            .call::<_, _, ()>(method, &(first.id.as_str(),))
            .await
            .unwrap_err();
        assert_eq!(error(e), "UnknownClip", "{method}");
    }
    assert_eq!(waiting(&pb).await, std::slice::from_ref(&second));

    // A click on the notification opens the window; the copy still waits.
    desktop
        .press(&dc, n2, "default", || *gui.0.lock().unwrap() > 0)
        .await;
    assert_eq!(waiting(&pb).await, std::slice::from_ref(&second));

    // "Copy": written, without another notification, and not sent back.
    clipboard.fake.simulate_foreign_copy("take me");
    next_waiting(&pb, &second.id).await;
    let (n3, _) = shown(&desktop, 4).await;
    press_until_gone(&pb, &dc, n3, "0").await;
    let applied = async {
        for _ in 0..(WAIT.as_millis() / 50) {
            if counter(&pb, "Applied").await == 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    };
    assert!(applied.await, "the copy is on the clipboard");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(desktop.shown.lock().unwrap().len(), 4, "no news of it");
    assert_eq!(offers_received(&pa).await, 0, "not sent back");
    assert!(clipboard.fake.writes().is_empty());

    // "Discard".
    clipboard.fake.simulate_foreign_copy("not wanted");
    next_waiting(&pb, "").await;
    let (n4, _) = shown(&desktop, 5).await;
    press_until_gone(&pb, &dc, n4, "1").await;
    assert_eq!(counter(&pb, "Applied").await, 1);

    // A password: announced, never shown.
    setting(&pa, "SyncSensitive", true).await;
    grant(&pa, &b_id, "SendSensitive", Variant::from(true)).await;
    grant(&pb, &a_id, "ReceiveSensitive", Variant::from(true)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    clipboard.fake.simulate_sensitive_copy("hunter2 hunter2");
    let password = next_waiting(&pb, "").await;
    assert_eq!((password.sensitive, password.size), (true, None));
    let (n5, note) = shown(&desktop, 6).await;
    assert_eq!(note.summary, "Password from a");
    assert_eq!(note.body, "It is not shown");
    for method in ["WaitingClipText", "WaitingClipImage"] {
        let e = pb
            .call::<_, _, ()>(method, &(password.id.as_str(),))
            .await
            .unwrap_err();
        assert_eq!(error(e), "Refused", "{method}");
    }
    let () = pb
        .call("DiscardClip", &(password.id.as_str(),))
        .await
        .unwrap();
    closed(&desktop, n5).await;

    // By hand: an ordinary copy stays here, what is sent on purpose arrives. With the text
    // hidden, the notification says only what and how large.
    setting(&pb, "NotificationText", false).await;
    grant(&pa, &b_id, "Send", Variant::from("manual")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    clipboard.fake.simulate_foreign_copy("only by hand");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(waiting(&pb).await.is_empty());
    let () = pa.call("SendClipboardNow", &()).await.unwrap();
    next_waiting(&pb, "").await;
    let (n6, note) = shown(&desktop, 7).await;
    assert_eq!(note.body, "Text, 12 bytes");

    // "Sync" off drops what waits.
    let () = pb.call("SetPaused", &(true,)).await.unwrap();
    closed(&desktop, n6).await;
    assert!(waiting(&pb).await.is_empty());
    assert_eq!(counter(&pb, "Applied").await, 1);
    a.shutdown().await;
}

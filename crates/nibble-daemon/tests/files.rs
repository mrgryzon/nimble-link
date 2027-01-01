// SPDX-License-Identifier: GPL-3.0-or-later
//! Files between two daemons over D-Bus, with a stand-in for the desktop's notifications and file
//! manager on the private bus of the receiver.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::desktop::{Desktop, Shown, api, nibbled, set};
use common::{Bus, Counting, SeqConnector, WAIT, loopback, until};
use nibble_clipboard::FakeBackend;
use nibble_daemon::daemon::{self, Options};
use nibble_daemon::dto::{ListingDto, PeerDto, SettingsDto, SharedFolderDto, TransferDto};
use zbus::{Proxy, Variant};

/// The last state of each transfer that `FilesChanged` reported.
fn watch(p: &Proxy<'static>) -> Arc<Mutex<HashMap<u64, TransferDto>>> {
    use futures_util::StreamExt;
    let seen = Arc::new(Mutex::new(HashMap::new()));
    let (s, p) = (seen.clone(), p.clone());
    tokio::spawn(async move {
        let mut signals = p.receive_signal("FilesChanged").await.unwrap();
        while let Some(m) = signals.next().await {
            let t: TransferDto = m.body().deserialize().unwrap();
            s.lock().unwrap().insert(t.id, t);
        }
    });
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_sent_shown_and_asked_for() {
    let (Some(bus_a), Some(bus_b)) = (Bus::isolated(), Bus::isolated()) else {
        return;
    };
    // Not hidden, or it could not be the folder for received files.
    let t = tempfile::Builder::new()
        .prefix("nibble-files-")
        .tempdir()
        .unwrap();
    let (desktop, dc) = Desktop::on(&bus_b).await;
    let fake = Counting::new(FakeBackend::new());
    let a = daemon::start(
        Options {
            no_dbus: false,
            session_bus_address: Some(bus_a.address.clone()),
            ..loopback(&t.path().join("a"), "a")
        },
        Some(SeqConnector::one(&fake)),
    )
    .await
    .unwrap();
    let _b = nibbled(&bus_b, &t.path().join("b"));
    let (pa, pb) = (api(&bus_a).await, api(&bus_b).await);

    // The folder has to exist.
    let folder = t.path().join("received files");
    let path = folder.to_str().unwrap();
    let e = set(&pb, "SetSettings", None, "FileFolder", path)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("InvalidSetting"), "{e}");
    let hidden = t.path().join(".autostart");
    std::fs::create_dir(&hidden).unwrap();
    let e = set(
        &pb,
        "SetSettings",
        None,
        "FileFolder",
        hidden.to_str().unwrap(),
    )
    .await
    .unwrap_err();
    let why = "hidden folders cannot be used: programs start from some of them";
    assert!(
        e.to_string().contains("InvalidSetting") && e.to_string().contains(why),
        "{e}"
    );
    std::fs::create_dir(&folder).unwrap();
    // Nor is one in which no file can be made.
    let mode = |m| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o500);
    // Root may do it all the same.
    if std::fs::File::create(folder.join("probe")).is_err() {
        let e = set(&pb, "SetSettings", None, "FileFolder", path)
            .await
            .unwrap_err();
        let why = "files cannot be saved in this folder";
        assert!(
            e.to_string().contains("InvalidSetting") && e.to_string().contains(why),
            "{e}"
        );
    } else {
        std::fs::remove_file(folder.join("probe")).unwrap();
    }
    mode(0o700);
    set(&pb, "SetSettings", None, "FileFolder", path)
        .await
        .unwrap();
    let s: SettingsDto = pb.call("GetSettings", &()).await.unwrap();
    assert_eq!(s.file_folder, path);

    let (link, _): (String, u32) = pb.call("OpenPairingWindow", &()).await.unwrap();
    let _: u64 = pa.call("PairFromLink", &(link,)).await.unwrap();
    let paired = desktop.wait(1).await;
    assert_eq!(paired.summary, "Paired");
    assert!(until(WAIT, || a.daemon.core().peers().len() == 1).await);
    let b_id = a.daemon.core().peers()[0].id.to_string();
    let peers: Vec<PeerDto> = pb.call("Peers", &()).await.unwrap();
    assert_eq!(peers[0].files, "save");
    let a_id = peers[0].id.clone();

    let (seen_a, seen_b) = (watch(&pa), watch(&pb));
    let one = t.path().join("one <b>.txt");
    std::fs::write(&one, "hello").unwrap();
    let send = async || -> zbus::Result<u64> {
        pa.call("SendFiles", &(&b_id, vec![one.to_str().unwrap()]))
            .await
    };
    let state = |id: u64| {
        let s = seen_a.lock().unwrap();
        s.get(&id).cloned().filter(|t| t.state == "ended")
    };

    // Saved without a question, and shown.
    let id = send().await.unwrap();
    let n = desktop.wait(2).await;
    assert_eq!(n.summary, "1 file received");
    assert_eq!(n.body, "From a:\none \u{2039}b\u{203a}.txt");
    assert_eq!(n.actions, ["0", "Open folder"]);
    assert_eq!(std::fs::read(folder.join("one <b>.txt")).unwrap(), b"hello");
    assert!(until(WAIT, || state(id).is_some()).await);
    assert_eq!(state(id).unwrap().saved.unwrap(), ["one <b>.txt"]);
    let folders = desktop.folders.clone();
    desktop
        .press(&dc, 2, "0", || !folders.lock().unwrap().is_empty())
        .await;
    let uri = folders.lock().unwrap()[0].clone();
    assert!(
        uri.starts_with("file:///") && uri.ends_with("/received%20files"),
        "{uri}"
    );

    // Asked, and accepted with the button.
    let e = set(&pb, "SetPeerGrants", Some(&a_id), "Files", "maybe")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("InvalidArgument"), "{e}");
    set(&pb, "SetPeerGrants", Some(&a_id), "Files", "ask")
        .await
        .unwrap();
    let id = send().await.unwrap();
    let n = desktop.wait(3).await;
    assert_eq!(n.summary, "Save 1 file?");
    assert_eq!(n.actions, ["0", "Accept", "1", "Decline"]);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    desktop.press(&dc, 3, "0", || state(id).is_some()).await;
    assert!(folder.join("one <b> (1).txt").exists());
    desktop.wait(4).await;

    // Declined over D-Bus: the question leaves the screen.
    let id = send().await.unwrap();
    desktop.wait(5).await;
    let open: Vec<TransferDto> = pb.call("FileTransfers", &()).await.unwrap();
    assert_eq!((open.len(), open[0].state.as_str()), (1, "asking"));
    assert_eq!(open[0].names, ["one <b>.txt"]);
    let () = pb.call("AnswerFiles", &(open[0].id, false)).await.unwrap();
    assert!(until(WAIT, || state(id).is_some()).await);
    assert_eq!(
        state(id).unwrap().failed.unwrap(),
        [(0, "the other device declined".to_owned())]
    );
    assert!(until(WAIT, || desktop.closed.lock().unwrap().contains(&5)).await);

    // Cancelled by the sender.
    let id = send().await.unwrap();
    desktop.wait(6).await;
    let () = pa.call("CancelFiles", &(id,)).await.unwrap();
    assert!(until(WAIT, || desktop.closed.lock().unwrap().contains(&6)).await);
    assert!(state(id).is_some());
    assert!(!seen_b.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);

    // "Open folder" with no file manager: the portal is asked, and its failure is told.
    set(&pb, "SetPeerGrants", Some(&a_id), "Files", "save")
        .await
        .unwrap();
    desktop.no_file_manager.store(true, Ordering::SeqCst);
    let calls = desktop.portal_calls.clone();
    let pressed = async |nth: usize, called: u32| {
        desktop
            .press(&dc, nth as u32, "0", || {
                calls.load(Ordering::SeqCst) == called
            })
            .await;
    };
    let told = |n: Shown| {
        assert_eq!(n.summary, "No app to open the folder");
        assert_eq!(n.body, folder.to_str().unwrap());
    };
    desktop.portal_response.store(2, Ordering::SeqCst);
    send().await.unwrap();
    desktop.wait(7).await;
    pressed(7, 1).await;
    told(desktop.wait(8).await);
    // It did open it: nothing more to say.
    desktop.portal_response.store(0, Ordering::SeqCst);
    send().await.unwrap();
    desktop.wait(9).await;
    pressed(9, 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(desktop.shown.lock().unwrap().len(), 9);
    // No portal at all.
    dc.release_name("org.freedesktop.portal.Desktop")
        .await
        .unwrap();
    send().await.unwrap();
    desktop.wait(10).await;
    let shown = desktop.shown.clone();
    desktop
        .press(&dc, 10, "0", || shown.lock().unwrap().len() == 11)
        .await;
    told(desktop.wait(11).await);
    let e = pa
        .call::<_, _, u64>("SendFiles", &(&b_id, vec!["one.txt"]))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("InvalidArgument"), "{e}");
    let e = pa
        .call::<_, _, u64>("SendFiles", &(&b_id, Vec::<&str>::new()))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("InvalidArgument"), "{e}");
    a.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_folders_are_set_up_browsed_and_copied_from() {
    let (Some(bus_a), Some(bus_b)) = (Bus::isolated(), Bus::isolated()) else {
        return;
    };
    // Without the usual leading dot: nothing in a hidden folder can be shared.
    let t = tempfile::Builder::new()
        .prefix("nibble-daemon-")
        .tempdir()
        .unwrap();
    let mut daemons = Vec::new();
    for (bus, name) in [(&bus_a, "a"), (&bus_b, "b")] {
        let options = Options {
            no_dbus: false,
            session_bus_address: Some(bus.address.clone()),
            ..loopback(&t.path().join(name), name)
        };
        let fake = Counting::new(FakeBackend::new());
        let d = daemon::start(options, Some(SeqConnector::one(&fake))).await;
        daemons.push(d.unwrap());
    }
    let (pa, pb) = (api(&bus_a).await, api(&bus_b).await);
    let (share, inbox) = (t.path().join("Docs"), t.path().join("inbox"));
    std::fs::create_dir_all(share.join("sub")).unwrap();
    std::fs::create_dir(&inbox).unwrap();
    std::fs::write(share.join("sub/f"), "hello").unwrap();
    set(
        &pb,
        "SetSettings",
        None,
        "FileFolder",
        inbox.to_str().unwrap(),
    )
    .await
    .unwrap();
    let (link, _): (String, u32) = pa.call("OpenPairingWindow", &()).await.unwrap();
    let _: u64 = pb.call("PairFromLink", &(link,)).await.unwrap();
    let connected = |i: usize| {
        let peers = daemons[i].daemon.core().peers();
        peers
            .first()
            .is_some_and(|p| p.state == nibble_core::PeerState::Connected)
    };
    assert!(until(WAIT, || connected(0) && connected(1)).await);
    let peers: Vec<PeerDto> = pa.call("Peers", &()).await.unwrap();
    assert!(!peers[0].browse);
    // Neither may look yet.
    assert_eq!(peers[0].may_browse, Some(false));
    let b_id = peers[0].id.clone();
    let a_id = daemons[1].daemon.core().peers()[0].id.to_string();

    // What cannot be shared is refused with a reason.
    let own = t.path().join("a");
    let e = pa
        .call::<_, _, SharedFolderDto>("ShareFolder", &(own.to_str().unwrap(),))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("Error.Refused"), "{e}");
    let f: SharedFolderDto = pa
        .call("ShareFolder", &(share.to_str().unwrap(),))
        .await
        .unwrap();
    assert_eq!((f.name.as_str(), Path::new(&f.folder)), ("Docs", &*share));
    let list: Vec<SharedFolderDto> = pa.call("SharedFolders", &()).await.unwrap();
    assert_eq!(list, std::slice::from_ref(&f));
    assert!(f.available);
    let away = share.with_extension("away");
    std::fs::rename(&share, &away).unwrap();
    let list: Vec<SharedFolderDto> = pa.call("SharedFolders", &()).await.unwrap();
    assert!(!list[0].available);
    std::fs::rename(&away, &share).unwrap();

    let browse = async |folder: u32, path: Vec<&str>| -> zbus::Result<ListingDto> {
        pb.call("Browse", &(&a_id, folder, path)).await
    };
    let e = browse(0, vec![]).await.unwrap_err();
    assert!(e.to_string().contains("does not share folders"), "{e}");
    let on = HashMap::from([("Browse", Variant::from(true))]);
    let () = pa.call("SetPeerGrants", &(&b_id, on)).await.unwrap();
    let mut top = browse(0, vec![]).await;
    for _ in 0..100 {
        if top.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        top = browse(0, vec![]).await;
    }
    assert_eq!(top.unwrap().entries, [("Docs".into(), true, 0, 0, f.id)]);
    let may_browse = async || -> Option<bool> {
        let peers: Vec<PeerDto> = pb.call("Peers", &()).await.unwrap();
        peers[0].may_browse
    };
    assert_eq!(may_browse().await, Some(true));
    let sub = browse(f.id, vec!["sub"]).await.unwrap();
    assert_eq!((sub.entries[0].0.as_str(), sub.entries[0].2), ("f", 5));
    let e = browse(f.id, vec![".."]).await.unwrap_err();
    assert!(e.to_string().contains("not available"), "{e}");

    let _: u64 = pb
        .call("CopyFiles", &(&a_id, f.id, vec!["sub"], vec![("f", 5u64)]))
        .await
        .unwrap();
    let there = || std::fs::read(inbox.join("f")).is_ok_and(|d| d == b"hello");
    assert!(until(WAIT, there).await);
    let e = pb
        .call::<_, _, u64>(
            "CopyFiles",
            &(&a_id, f.id, vec!["sub"], vec![("../f", 5u64)]),
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("InvalidSetting"), "{e}");

    let d: nibble_daemon::dto::DiagnosticsDto = pa.call("Diagnostics", &()).await.unwrap();
    let c = &d.peer_counters[0].counters;
    assert!(c["BrowseRequests"] >= 3 && c["LastBrowse"] > 0);
    let () = pa.call("UnshareFolder", &(f.id,)).await.unwrap();
    assert!(browse(f.id, vec![]).await.is_err());
    let mut daemons = daemons.into_iter();
    daemons.next().unwrap().shutdown().await;
    // Not connected: the key is absent.
    for _ in 0..100 {
        if may_browse().await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(may_browse().await, None);
    for d in daemons {
        d.shutdown().await;
    }
}

/// Wait for a MiB of the file that is arriving in `dir`, and look often: it is soon complete.
async fn arriving(dir: &Path) {
    let end = std::time::Instant::now() + WAIT;
    while part(dir) <= 1 << 20 {
        assert!(std::time::Instant::now() < end, "nothing arrives");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Bytes of the unfinished file in `dir`.
fn part(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    entries
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_off_stops_files_and_folders_until_it_is_on_again() {
    const LEN: usize = 96 << 20;
    let (Some(bus_a), Some(bus_b)) = (Bus::isolated(), Bus::isolated()) else {
        return;
    };
    let t = tempfile::Builder::new()
        .prefix("nibble-off-")
        .tempdir()
        .unwrap();
    let start = async |bus: &Bus, name: &str| {
        let options = Options {
            no_dbus: false,
            session_bus_address: Some(bus.address.clone()),
            ..loopback(&t.path().join(name), name)
        };
        let fake = Counting::new(FakeBackend::new());
        daemon::start(options, Some(SeqConnector::one(&fake)))
            .await
            .unwrap()
    };
    let a = start(&bus_a, "a").await;
    let b = start(&bus_b, "b").await;
    let (pa, pb) = (api(&bus_a).await, api(&bus_b).await);
    let dir = |name: &str| {
        let d = t.path().join(name);
        std::fs::create_dir(&d).unwrap();
        d
    };
    let (inbox_a, inbox_b, share) = (dir("inbox-a"), dir("inbox-b"), dir("Docs"));
    for (p, inbox) in [(&pa, &inbox_a), (&pb, &inbox_b)] {
        let path = inbox.to_str().unwrap();
        set(p, "SetSettings", None, "FileFolder", path)
            .await
            .unwrap();
    }
    let big: Vec<u8> = (0..LEN as u32).map(|i| (i % 251) as u8).collect();
    let file = |name: &str, data: &[u8]| {
        let path = t.path().join(name);
        std::fs::write(&path, data).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let (to_a, to_b) = (file("to-a", &big), file("to-b", &big));
    let (late, own) = (file("late", b"late"), file("own", b"own"));

    let (link, _): (String, u32) = pa.call("OpenPairingWindow", &()).await.unwrap();
    let _: u64 = pb.call("PairFromLink", &(link,)).await.unwrap();
    let (a_id, b_id) = (
        a.daemon.core().identity().device_id,
        b.daemon.core().identity().device_id,
    );
    let both = |a: &daemon::Running| {
        common::connected(&a.daemon, &b_id) && common::connected(&b.daemon, &a_id)
    };
    let neither = |a: &daemon::Running| {
        !common::connected(&a.daemon, &b_id) && !common::connected(&b.daemon, &a_id)
    };
    assert!(until(WAIT, || both(&a)).await);
    let _: SharedFolderDto = pa
        .call("ShareFolder", &(share.to_str().unwrap(),))
        .await
        .unwrap();
    let (a_id_s, b_id_s) = (a_id.to_string(), b_id.to_string());
    let on = HashMap::from([("Browse", Variant::from(true))]);
    let () = pa.call("SetPeerGrants", &(&b_id_s, on)).await.unwrap();
    let browse = async || -> zbus::Result<ListingDto> {
        pb.call("Browse", &(&a_id_s, 0u32, Vec::<&str>::new()))
            .await
    };
    let mut seen = browse().await;
    for _ in 0..100 {
        if seen.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        seen = browse().await;
    }
    seen.unwrap();

    // The core stays on the network for a moment after a pairing, whatever the policy.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Off in the middle of receiving.
    let _: u64 = pb.call("SendFiles", &(&a_id_s, vec![&to_a])).await.unwrap();
    arriving(&inbox_a).await;
    let () = pa.call("SetPaused", &(true,)).await.unwrap();
    assert!(until(WAIT, || neither(&a) && a.daemon.core().is_silent()).await);
    let have = part(&inbox_a);
    assert!(have > 0 && have < LEN as u64, "{have}");
    assert_eq!(a.daemon.listening_port(), 0);
    // Nothing arrives, nothing is answered, nothing can be asked for.
    let _: u64 = pb.call("SendFiles", &(&a_id_s, vec![&late])).await.unwrap();
    assert!(browse().await.is_err());
    let refused = |r: zbus::Result<()>| {
        let e = r.unwrap_err().to_string();
        assert!(
            e.contains("Error.Paused") && e.contains("Sync is off"),
            "{e}"
        );
    };
    refused(pa.call("SendClipboardNow", &()).await);
    let send = (&b_id_s, vec![&own]);
    refused(pa.call::<_, _, u64>("SendFiles", &send).await.map(drop));
    let list = (&b_id_s, 0u32, Vec::<&str>::new());
    let listed = pa.call::<_, _, ListingDto>("Browse", &list);
    refused(listed.await.map(drop));
    let copy = (&b_id_s, 1u32, Vec::<&str>::new(), vec![("f", 1u64)]);
    refused(pa.call::<_, _, u64>("CopyFiles", &copy).await.map(drop));

    // A restart stays off.
    a.shutdown().await;
    let a = start(&bus_a, "a").await;
    assert!(a.daemon.paused() && a.daemon.core().is_silent());
    assert_eq!(a.daemon.listening_port(), 0);
    assert!(!until(Duration::from_secs(2), || !neither(&a)).await);
    assert!(!inbox_a.join("late").exists());
    assert_eq!(part(&inbox_a), have);
    let pa = api(&bus_a).await;

    // On again: the transfer goes on, and the offer made meanwhile arrives.
    let () = pa.call("SetPaused", &(false,)).await.unwrap();
    let arrived = |p: &Path, want: &[u8]| std::fs::read(p).is_ok_and(|d| d == want);
    assert!(until(WAIT, || both(&a)).await);
    assert!(until(WAIT, || arrived(&inbox_a.join("late"), b"late")).await);
    assert!(until(WAIT, || arrived(&inbox_a.join("to-a"), &big)).await);

    // The same while sending.
    let _: u64 = pa.call("SendFiles", &(&b_id_s, vec![&to_b])).await.unwrap();
    arriving(&inbox_b).await;
    let () = pa.call("SetPaused", &(true,)).await.unwrap();
    assert!(until(WAIT, || neither(&a)).await);
    let have = part(&inbox_b);
    assert!(have > 0 && have < LEN as u64, "{have}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(part(&inbox_b), have);
    let () = pa.call("SetPaused", &(false,)).await.unwrap();
    assert!(until(WAIT, || arrived(&inbox_b.join("to-b"), &big)).await);

    // "Sync" off says nothing about the network; on again, the choice holds as before.
    set(&pa, "SetSettings", None, "SyncOn", "chosen")
        .await
        .unwrap();
    let silent = async |want: &str| {
        for _ in 0..200 {
            if pa.get_property::<String>("Silent").await.unwrap() == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("Silent is not {want:?}");
    };
    silent("network-not-chosen").await;
    let () = pa.call("SetPaused", &(true,)).await.unwrap();
    silent("").await;
    let () = pa.call("SetPaused", &(false,)).await.unwrap();
    silent("network-not-chosen").await;
    assert!(a.daemon.core().is_silent());

    a.shutdown().await;
    b.shutdown().await;
}

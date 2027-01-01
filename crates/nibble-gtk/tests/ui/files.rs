// SPDX-License-Identifier: GPL-3.0-or-later
//! Sending files between two daemons on loopback. Running transfers pass too fast for a picture
//! there, so those are given to the window as the daemon's signals would.

use gtk::pango;
use nibble_gtk::client::{FileAccess, FileState, Peer, PeerState, Transfer};

use super::*;

/// Names of files are private: the outer process searches the logs for them.
const NAMES: [&str; 4] = [
    "geheim-bericht.pdf",
    "geheim <b>plan</b>.txt",
    "geheim-photo.jpg",
    "geheim Quarterly report of the whole northern region, final version 7 (reviewed twice).tar.gz",
];

fn make(dir: &Path, names: &[&str]) -> Vec<String> {
    std::fs::create_dir_all(dir).unwrap();
    names
        .iter()
        .map(|name| {
            // "/" cannot be in a name.
            let path = dir.join(name.replace('/', "_"));
            std::fs::write(&path, vec![7; 200_000]).unwrap();
            path.to_str().unwrap().to_owned()
        })
        .collect()
}

fn chosen(paths: &[String]) -> Vec<gio::File> {
    paths.iter().map(gio::File::for_path).collect()
}

impl Ui {
    #[track_caller]
    pub(super) fn shows(&self, part: &str) {
        let has = || self.texts().iter().any(|t| t.contains(part));
        let deadline = Instant::now() + WAIT;
        while !has() {
            assert!(Instant::now() < deadline, "{part}: {:?}", self.texts());
            pump(Duration::from_millis(10));
        }
    }

    pub(super) fn gone(&self, part: &str) {
        wait(part, || !self.texts().iter().any(|t| t.contains(part)));
    }

    /// Wait until the toasts are gone, so that they are not in the next picture.
    pub(super) fn no_toast(&self, part: &str) {
        self.gone(part);
        pump(Duration::from_millis(300));
    }

    pub(super) fn close_message(&self) {
        let dialog = self.window.widget().visible_dialog().expect("a message");
        dialog.force_close();
        wait("closed", || self.window.widget().visible_dialog().is_none());
        pump(Duration::from_millis(300));
    }

    pub(super) fn button(&self, text: &str) -> gtk::Button {
        self.widgets::<gtk::Label>()
            .into_iter()
            .filter(|l| l.label() == text)
            .find_map(|l| l.ancestor(gtk::Button::static_type()))
            .and_downcast()
            .unwrap_or_else(|| panic!("button {text}: {:?}", self.texts()))
    }

    /// Scroll the page so that the widget with this text is in the picture.
    pub(super) fn scroll_to(&self, text: &str) {
        let label = self
            .widgets::<gtk::Label>()
            .into_iter()
            .find(|l| l.label() == text)
            .expect("label");
        let scrolled = label
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
            .expect("scrolled");
        let child = scrolled.child().expect("child");
        let point = label
            .compute_point(&child, &gtk::graphene::Point::new(0.0, 0.0))
            .expect("point");
        let adjustment = scrolled.vadjustment();
        adjustment.set_value(adjustment.value() + f64::from(point.y()) - 40.0);
        pump(Duration::from_millis(300));
    }
}

pub(super) fn sending(scene: &Scene) {
    let Scene {
        ui,
        daemons,
        app,
        dir,
    } = scene;
    std::fs::write(dir.join(SECRETS), "geheim\n").unwrap();
    let paths = make(&dir.join("send"), &NAMES);

    let pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let phone = daemons.start("phone", "Anna's phone", false);
    daemons.pair(&pc, &phone);
    wait("connected", || ui.status() == "Syncing with 1 device");
    let pc_id = pc.daemon.core().identity().device_id;
    let send_from_phone = |paths: &[String]| {
        let _guard = daemons.runtime.enter();
        phone.daemon.send_files(&pc_id, paths.to_vec()).unwrap();
    };

    // The device page: nothing to see of transfers, and the two rows.
    ui.open("Anna");
    let (send, access) = ui.window.file_rows().expect("file rows");
    assert_eq!(Ui::label_of(&send), "Send files");
    assert_eq!(access.title(), "Files from this device");
    assert_eq!(access.selected(), 0);
    assert!(!ui.texts().contains(&"Transfers".to_owned()));
    ui.scroll_to("Files");
    ui.picture("files-device");
    // No choice is cut off in a narrow window.
    ui.resize(360);
    ui.scroll_to("Files");
    for choice in 0..3 {
        access.set_selected(choice);
        pump(Duration::from_millis(300));
        let shown = ui
            .widgets::<gtk::Label>()
            .into_iter()
            .filter(|l| l.is_mapped() && l.ancestor(adw::ComboRow::static_type()).is_some())
            .filter(|l| l.label() != "Files from this device")
            .collect::<Vec<_>>();
        assert!(!shown.is_empty());
        for label in shown {
            assert!(!label.layout().is_ellipsized(), "{}", label.label());
        }
        ui.picture(&format!("files-device-360-{choice}"));
    }
    access.set_selected(0);
    wait("sent", || !ui.window.busy());
    ui.resize(480);

    // An older daemon says nothing about files: the rows are not there.
    let id = ui.window.open_device().unwrap();
    let old = Peer {
        id: id.clone(),
        name: "Anna's phone".into(),
        state: PeerState::Connected,
        ..Peer::default()
    };
    ui.window.inject_peer(old.clone());
    assert!(ui.window.file_rows().is_none());
    ui.window.send_files(&chosen(&paths[..1]));
    let new = Peer {
        files: Some(FileAccess::Save),
        ..old
    };
    ui.window.inject_peer(new);
    let (_, access) = ui.window.file_rows().expect("file rows");

    // "Ask each time" reaches the daemon, and stays.
    access.set_selected(1);
    wait("sent", || !ui.window.busy());
    pump(Duration::from_millis(300));
    assert_eq!(access.selected(), 1);
    let phone_id = phone.daemon.core().identity().device_id;
    let stored = pc.daemon.core().peer(&phone_id).unwrap();
    assert_eq!(format!("{:?}", stored.files), "Ask");

    // A question: accept it.
    send_from_phone(&paths[..3]);
    ui.shows("wants to send 3 files. Waiting for your answer.");
    ui.shows("and 2 more");
    ui.scroll_to("Transfers");
    ui.picture("files-question-device");
    ui.back();
    ui.shows("wants to send 3 files");
    ui.picture("files-question");
    ui.resize(360);
    ui.picture("files-question-360");
    ui.resize(480);
    ui.press("Accept");
    ui.shows("Received 3 files from Anna's phone");
    ui.shows("Open folder");
    ui.picture("files-received");
    ui.resize(360);
    let open = ui.button("Open folder");
    let label = open.child().and_downcast::<gtk::Label>();
    assert!(!label.is_some_and(|l| l.layout().is_ellipsized()));
    ui.picture("files-received-360");
    ui.resize(480);
    ui.gone("Transfers");
    ui.no_toast("Received 3 files");

    // Another: decline it.
    send_from_phone(&paths[..1]);
    ui.shows("wants to send a file.");
    ui.press("Decline");
    ui.shows("Transfer cancelled");
    ui.gone("Transfers");
    ui.no_toast("Transfer cancelled");

    // From here to the phone, which saves without asking.
    ui.open("Anna");
    ui.window.send_files(&chosen(&paths[..2]));
    ui.shows("Sent 2 files to Anna's phone");
    ui.no_toast("Sent 2 files");

    // A folder is not sent.
    ui.window
        .send_files(&[gio::File::for_path(dir.join("send"))]);
    ui.shows("Folders cannot be sent. Choose files.");
    ui.picture("files-folder-refused");
    ui.no_toast("Folders cannot");

    // Not connected: the files wait. A fifth transfer is one too many.
    daemons.stop(phone);
    wait("offline", || {
        ui.texts().contains(&"Last seen just now".to_owned())
    });
    for _ in 0..4 {
        ui.window.send_files(&chosen(&paths[3..]));
    }
    let waiting = "Waiting for Anna's phone. Files are sent when it is connected again.";
    wait("four wait", || {
        ui.texts().iter().filter(|t| *t == waiting).count() == 4
    });
    ui.shows(".tar.gz");
    ui.picture("files-waiting");
    ui.window.send_files(&chosen(&paths[..1]));
    wait("the message", || {
        ui.window.widget().visible_dialog().is_some()
    });
    ui.shows("Files were not sent to Anna's phone");
    // Refused before the daemon looked at the file: no name, one sentence.
    ui.shows("Too many transfers at once.");
    pump(Duration::from_millis(300));
    ui.picture("files-failure");
    ui.close_message();

    // A window opened now reads what is open.
    let second = Ui {
        window: Window::new(app),
        pictures: ui.pictures.clone(),
    };
    second.window.widget().present();
    wait("a new window lists them", || {
        second.texts().iter().filter(|t| *t == waiting).count() == 4
    });
    second.window.widget().destroy();

    // "Cancel" ends each.
    ui.back();
    ui.shows(waiting);
    for left in (0..4).rev() {
        ui.press("Cancel");
        wait("cancelled", || {
            ui.texts().iter().filter(|t| *t == waiting).count() == left
        });
    }
    ui.gone("Transfers");
    ui.no_toast("Transfer cancelled");

    running(ui, &phone_id.to_string());
    refused(ui, &phone_id.to_string());
    settings(ui, &pc, dir);
}

fn transfer(peer: &str, id: u64, incoming: bool, names: &[&str]) -> Transfer {
    Transfer {
        id,
        peer: peer.to_owned(),
        incoming,
        names: names.iter().map(|&n| n.to_owned()).collect(),
        total_bytes: 48_000_000,
        done_bytes: 12_000_000,
        state: FileState::Running,
        ..Transfer::default()
    }
}

/// A transfer each way, with a long name and one that looks like markup.
fn running(ui: &Ui, peer: &str) {
    let out = transfer(peer, 100, false, &[NAMES[3], NAMES[0]]);
    let mut back = transfer(peer, 101, true, &[NAMES[1]]);
    ui.window.inject_transfer(out.clone());
    ui.window.inject_transfer(back.clone());
    // Not connected, but the bytes of a running one say it moves.
    ui.shows("Sending to Anna's phone");
    ui.shows("Receiving from Anna's phone");
    ui.shows("geheim <b>plan</b>.txt");

    // Progress changes the rows in place: the same buttons, the focus stays.
    let cancel = ui.button("Cancel");
    assert!(cancel.grab_focus());
    let bar = ui.widgets::<gtk::ProgressBar>()[0].clone();
    let mut further = out;
    further.done_bytes = 36_000_000;
    ui.window.inject_transfer(further);
    ui.shows("36.0");
    assert!((bar.fraction() - 0.75).abs() < 1e-9);
    assert_eq!(ui.button("Cancel"), cancel);
    assert!(cancel.is_focus(), "the focus stays");

    // The long name is cut in the middle, so that its end shows.
    let long = ui
        .widgets::<gtk::Label>()
        .into_iter()
        .find(|l| l.label() == NAMES[3])
        .expect("the long name");
    assert_eq!(long.ellipsize(), pango::EllipsizeMode::Middle);
    assert!(!long.uses_markup());

    ui.picture("files-running");
    ui.resize(360);
    assert!(long.layout().is_ellipsized());
    ui.picture("files-running-360");
    ui.open("Anna");
    ui.shows("Sending to Anna's phone");
    ui.picture("files-running-device-360");
    ui.back();
    ui.resize(480);

    back.state = FileState::Ended;
    back.saved = 1;
    back.folder = Some("/nowhere".into());
    ui.window.inject_transfer(back);
    ui.shows("Received 1 file from Anna's phone");
    ui.press("Open folder");
    ui.shows("The folder could not be opened");
    let mut out = transfer(peer, 100, false, &[NAMES[3], NAMES[0]]);
    out.state = FileState::Ended;
    out.saved = 2;
    ui.window.inject_transfer(out);
    ui.gone("Transfers");
    ui.no_toast("The folder could not");
    ui.no_toast("Sent 2 files");
}

/// The messages about failures that two daemons on one computer do not bring about.
fn refused(ui: &Ui, peer: &str) {
    let mut t = transfer(peer, 102, false, &[NAMES[0], NAMES[2]]);
    t.state = FileState::Ended;
    let why = "the other device does not accept files from this device";
    t.failed = vec![(0, why.into()), (1, why.into())];
    ui.window.inject_transfer(t);
    ui.shows("The other device does not accept files from this device.");
    pump(Duration::from_millis(300));
    ui.picture("files-not-accepted");
    ui.close_message();

    let mut t = transfer(peer, 103, true, &[NAMES[3], NAMES[1], NAMES[2]]);
    t.state = FileState::Ended;
    (t.saved, t.folder) = (1, Some("/nowhere".into()));
    t.failed = vec![
        (0, "not enough free space where the files are saved".into()),
        (1, "the file arrived damaged".into()),
    ];
    ui.window.inject_transfer(t);
    ui.shows("Not all files from Anna's phone arrived");
    ui.shows("1 of 3 files arrived.");
    ui.resize(360);
    ui.picture("files-partly-360");

    // Another failure while it is open is added to it, and closing it once is enough.
    let mut t = transfer(peer, 104, false, &[NAMES[0]]);
    t.state = FileState::Ended;
    t.failed = vec![(0, "the file cannot be read".into())];
    ui.window.inject_transfer(t);
    ui.shows("Some transfers failed");
    ui.shows("Files were not sent to Anna's phone");
    ui.shows("Not all files from Anna's phone arrived");
    pump(Duration::from_millis(300));
    ui.picture("files-several-failed-360");
    ui.resize(480);
    ui.picture("files-several-failed");
    let dialog = ui.window.widget().visible_dialog().expect("a message");
    let dialog = dialog.downcast::<adw::AlertDialog>().expect("alert");
    assert!(dialog.has_response("open"));
    ui.close_message();

    // The next one starts afresh.
    let mut t = transfer(peer, 105, false, &[NAMES[0]]);
    t.state = FileState::Ended;
    t.failed = vec![(0, "the file cannot be read".into())];
    ui.window.inject_transfer(t);
    ui.shows("Files were not sent to Anna's phone");
    assert!(!ui.texts().contains(&"Some transfers failed".to_owned()));
    ui.close_message();
}

fn settings(ui: &Ui, pc: &Running, dir: &Path) {
    WidgetExt::activate_action(ui.window.widget(), "win.settings", None).unwrap();
    wait("settings", || ui.window.settings_loaded());
    ui.shows("Folder for received files");
    let folder = || pc.daemon.settings().file_folder;
    let default = folder();
    assert!(default.ends_with("Nibble Link"), "the default folder");
    let other = dir.join("received here");
    std::fs::create_dir(&other).unwrap();
    ui.window.choose_folder(&gio::File::for_path(&other));
    wait("chosen", || {
        !ui.window.busy() && folder() == other.to_str().unwrap()
    });
    ui.shows("received here");
    ui.scroll_to("Folder for received files");
    ui.picture("files-settings");
    ui.resize(360);
    ui.picture("files-settings-360");
    ui.resize(480);

    // A folder that programs may start from: the daemon's reason, and the choice stays.
    let hidden = dir.join(".hidden");
    std::fs::create_dir(&hidden).unwrap();
    ui.window.choose_folder(&gio::File::for_path(&hidden));
    wait("the reason", || {
        ui.window.widget().visible_dialog().is_some_and(|d| {
            d.downcast::<adw::AlertDialog>().is_ok_and(|d| {
                d.body() == "Hidden folders cannot be used: programs start from some of them."
            })
        })
    });
    ui.picture("files-settings-hidden");
    ui.close_message();
    wait("kept", || !ui.window.busy());
    assert_eq!(folder(), other.to_str().unwrap());

    let row = ui
        .widgets::<adw::ButtonRow>()
        .into_iter()
        .find(|r| r.title() == "Use default")
        .expect("Use default");
    assert!(WidgetExt::activate(&row));
    wait("the default again", || {
        !ui.window.busy() && folder() == default
    });
    ui.shows("Nibble Link");
    ui.gone("received here");
}

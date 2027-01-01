// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared folders between two daemons on loopback: sharing here, looking through the other
//! device's and copying from it. States that do not come about on loopback are given to the page
//! as the daemon's answers would.

use nibble_daemon::daemon::GrantChanges;
use nibble_gtk::client::{Entry, Error, Listing, Peer, PeerState, Refusal};

use super::*;

/// Names are private: the outer process searches the logs for them.
// No "/" can be in a name.
const MARKUP: &str = "geheim <b>x &amp;.txt";
const PLAIN: &str = "geheim-report.pdf";
const BIG: usize = 5000;

fn long_name() -> String {
    format!("geheim {}last.tar.gz", "very long name ".repeat(11))
}

fn file(dir: &Path, name: &str, len: usize) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), vec![7; len]).unwrap();
}

/// Press a key on a virtual keyboard, as a user would.
pub(super) fn key(name: &str) {
    wtype(&["-k", name]);
}

/// The same with a modifier held.
fn key_with(modifier: &str, name: &str) {
    wtype(&["-M", modifier, "-k", name, "-m", modifier]);
}

fn wtype(keys: &[&str]) {
    let mut keyboard = Killed(
        Command::new("wtype")
            .args(["-s", "200"])
            .args(keys)
            .args(["-s", "200"])
            .spawn()
            .expect("wtype"),
    );
    wait("the key", || keyboard.0.try_wait().unwrap().is_some());
    pump(Duration::from_millis(200));
}

impl Ui {
    /// The widget that has the keyboard focus.
    fn focused(&self) -> Option<gtk::Widget> {
        gtk::prelude::RootExt::focus(self.window.widget())
    }

    /// Wait for the folder page on top to list `count` entries; their names.
    #[track_caller]
    fn listed(&self, count: usize) -> Vec<String> {
        wait("listed", || {
            self.window
                .folder_list()
                .is_some_and(|(_, names)| names.len() == count)
        });
        pump(Duration::from_millis(300));
        self.window.folder_list().unwrap().1
    }

    /// Activate the entry `name` of the folder on top, as a click or Enter does.
    fn tap(&self, name: &str) {
        let (list, names) = self.window.folder_list().expect("a folder");
        let at = names.iter().position(|n| n == name).expect("entry");
        let at = u32::try_from(at).unwrap();
        list.activate_action("list.activate-item", Some(&at.to_variant()))
            .unwrap();
        pump(Duration::from_millis(100));
    }

    /// Go up one page.
    fn up(&self) {
        let view = self
            .widgets::<adw::NavigationView>()
            .into_iter()
            .next()
            .expect("navigation");
        assert!(view.pop());
        pump(Duration::from_millis(300));
    }

    /// The icon of the entry `name` and whether it is in the accent colour.
    fn tile(&self, name: &str) -> (String, bool) {
        let label = self
            .widgets::<gtk::Label>()
            .into_iter()
            .find(|l| l.label() == name)
            .expect("entry");
        let words = label.parent().expect("words");
        let tile = words.prev_sibling().and_downcast::<gtk::Image>();
        let tile = tile.expect("a tile");
        assert!(tile.has_css_class("nibble-tile"));
        (
            tile.icon_name().unwrap_or_default().into(),
            tile.has_css_class("nibble-on"),
        )
    }

    /// The list is a card that keeps away from the edges of the window.
    fn card(&self) {
        let (list, _) = self.window.folder_list().expect("a folder");
        let card = list.parent().expect("card");
        assert!(card.has_css_class("card"));
        let at = card.compute_bounds(self.window.widget()).expect("bounds");
        let width = self.window.widget().width() as f32;
        assert!(
            at.x() >= 12.0 && at.x() + at.width() <= width - 12.0,
            "{at:?}"
        );
    }

    /// The status page of the folder on top.
    fn status_page(&self) -> adw::StatusPage {
        self.widgets::<adw::StatusPage>().pop().expect("a status")
    }

    fn checked(&self) -> usize {
        self.widgets::<gtk::CheckButton>()
            .iter()
            .filter(|c| c.is_active())
            .count()
    }

    fn browse_button(&self) -> gtk::Button {
        self.window.browse_rows().expect("the rows").0
    }

    fn reason(&self) -> String {
        self.window.browse_reason().unwrap_or_default()
    }

    /// The reason is on the screen, once, below both buttons.
    fn reason_below_buttons(&self) {
        // Let it be laid out.
        pump(Duration::from_millis(300));
        let reason = self.reason();
        // The caption, not a toast with the same words.
        let labels = self.widgets::<gtk::Label>();
        let mut shown = labels
            .iter()
            .filter(|l| l.label() == reason && l.has_css_class("caption"));
        let label = shown.next().expect("the reason");
        assert!(label.is_mapped() && shown.next().is_none(), "{reason}");
        let top = |w: &gtk::Widget| w.compute_bounds(self.window.widget()).expect("bounds");
        let button = top(self.browse_button().upcast_ref());
        assert!(top(label.upcast_ref()).y() >= button.y() + button.height());
    }
}

fn why(text: &str) -> Refusal {
    Refusal {
        error: Error::Refused,
        why: Some(text.into()),
    }
}

pub(super) fn browsing(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    std::fs::write(dir.join(SECRETS), "geheim\n").unwrap();

    // What the phone shares: `Docs`, with two levels below, and `Big`.
    let docs = dir.join("phone-share/Docs");
    file(&docs, PLAIN, 2_000_000);
    file(&docs, MARKUP, 12);
    file(&docs, &long_name(), 100);
    file(&docs, "geheim\u{202e}gpj.exe", 1);
    file(&docs, "geheim\ntwo lines", 1);
    file(&docs.join("sub/deeper"), "geheim-deep", 3);
    std::fs::create_dir_all(docs.join("empty")).unwrap();
    let big = dir.join("phone-share/Big");
    for i in 0..BIG {
        file(&big, &format!("geheim-{i:04}.dat"), 0);
    }

    let pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let phone = daemons.start("phone", "Anna's phone", false);
    daemons.pair(&pc, &phone);
    wait("connected", || ui.status() == "Syncing with 1 device");
    let pc_id = pc.daemon.core().identity().device_id;
    let phone_id = phone.daemon.core().identity().device_id;
    let phone_may_be_looked_at = |on| {
        let change = GrantChanges {
            browse: Some(on),
            ..GrantChanges::default()
        };
        let _guard = daemons.runtime.enter();
        phone.daemon.set_peer_grants(&pc_id, change).unwrap();
    };

    // Not allowed by either side.
    ui.open("Anna");
    let (browse, may_look) = ui.window.browse_rows().expect("rows");
    assert_eq!(Ui::label_of(&browse), "Browse files");
    assert_eq!(may_look.title(), "May look through my shared folders");
    assert!(!may_look.is_active());
    wait("not allowed", || !browse.is_sensitive());
    assert_eq!(
        ui.reason(),
        "Anna's phone does not let this computer look through its folders. It can be turned on \
         there."
    );
    ui.reason_below_buttons();
    ui.picture("browse-device-not-allowed");

    // Allowing it while nothing is shared says so, with a way to the setting.
    assert!(!ui.texts().contains(&"No folders are shared.".to_owned()));
    may_look.set_active(true);
    wait("sent", || !ui.window.busy());
    ui.shows("No folders are shared.");
    assert!(pc.daemon.core().peer(&phone_id).unwrap().browse);
    ui.scroll_to("No folders are shared.");
    ui.picture("browse-nothing-shared");
    ui.resize(360);
    ui.picture("browse-nothing-shared-360");
    ui.resize(480);
    sharing(ui, &pc, dir);

    // The phone allows it.
    ui.open("Anna");
    for folder in [&docs, &big] {
        phone.daemon.share_folder(folder.to_str().unwrap()).unwrap();
    }
    phone_may_be_looked_at(true);
    wait("allowed", || ui.browse_button().is_sensitive());
    assert_eq!(ui.window.browse_reason(), None);
    ui.scroll_to("Browse files");
    ui.picture("browse-device");

    // "Sync" off: the rows say why, and nothing opens or is sent.
    let send = ui.window.file_rows().expect("file rows").0;
    assert!(send.is_sensitive());
    set_paused_elsewhere(true);
    wait("off", || !send.is_sensitive());
    assert!(!ui.browse_button().is_sensitive());
    assert_eq!(ui.reason(), "Sync is off");
    ui.reason_below_buttons();
    ui.scroll_to("Files");
    ui.picture("browse-device-sync-off");
    // A file that is dropped on the page all the same.
    ui.window
        .send_files(&[gio::File::for_path(dir.join(SECRETS))]);
    ui.shows("Sync is off");
    set_paused_elsewhere(false);
    wait("on again", || {
        send.is_sensitive() && ui.browse_button().is_sensitive()
    });

    assert!(WidgetExt::activate(&ui.browse_button()));
    assert!(ui.listed(2) == ["Big", "Docs"]);
    // Off while a folder is open.
    set_paused_elsewhere(true);
    ui.shows("Turn on “Sync” on the main page.");
    set_paused_elsewhere(false);
    assert!(ui.listed(2) == ["Big", "Docs"]);
    ui.shows("Shared folders");
    ui.picture("browse-top");
    ui.card();

    ui.tap("Docs");
    let names = ui.listed(5);
    // Folders first, then by name; the two that cannot be shown are counted.
    assert_eq!(names[..2], ["empty", "sub"]);
    assert!(names.contains(&MARKUP.to_owned()) && names.contains(&long_name()));
    ui.shows("2 items have names that cannot be shown.");
    let long = ui
        .widgets::<gtk::Label>()
        .into_iter()
        .find(|l| l.label() == long_name())
        .expect("the long name");
    assert_eq!(long.ellipsize(), gtk::pango::EllipsizeMode::Middle);
    assert!(long.is_single_line_mode() && !long.uses_markup());
    let markup = ui.widgets::<gtk::Label>();
    let markup = markup.iter().find(|l| l.label() == MARKUP).expect("markup");
    assert!(!markup.uses_markup());
    // Folders in the accent colour, files in grey; the list is a card with a margin.
    assert_eq!(ui.tile("sub"), ("folder-symbolic".into(), true));
    assert_eq!(ui.tile(PLAIN), ("text-x-generic-symbolic".into(), false));
    ui.card();
    ui.picture("browse-folder");
    ui.resize(360);
    assert!(long.layout().is_ellipsized());
    ui.picture("browse-folder-360");
    ui.resize(480);

    // An empty folder, and two levels down.
    ui.tap("empty");
    ui.shows("This folder is empty");
    // The dashed tiles, not an icon.
    assert!(ui.status_page().paintable().is_some());
    assert_eq!(ui.status_page().icon_name(), None);
    ui.picture("browse-empty");
    ui.up();
    ui.tap("sub");
    assert!(ui.listed(1) == ["deeper"]);
    ui.tap("deeper");
    assert!(ui.listed(1) == ["geheim-deep"]);
    assert_eq!(ui.window.folder_depth(), 4);
    ui.up();
    ui.up();

    // An answer for a folder that was left reaches nothing.
    ui.listed(5);
    let (list, names) = ui.window.folder_list().unwrap();
    let sub = u32::try_from(names.iter().position(|n| n == "sub").unwrap()).unwrap();
    list.activate_action("list.activate-item", Some(&sub.to_variant()))
        .unwrap();
    let view = ui.widgets::<adw::NavigationView>()[0].clone();
    assert!(view.pop());
    pump(Duration::from_millis(1000));
    assert_eq!(ui.window.folder_depth(), 2);
    assert!(ui.listed(5) == names);

    // The keyboard: the arrows move, Space and Enter choose a file.
    let bar = ui.button("Copy to this device");
    assert!(!bar.is_sensitive());
    ui.shows("0 selected");
    let first_file = names
        .iter()
        .position(|n| !["empty", "sub"].contains(&n.as_str()));
    list.scroll_to(
        u32::try_from(first_file.unwrap()).unwrap(),
        gtk::ListScrollFlags::FOCUS,
        None,
    );
    pump(Duration::from_millis(200));
    key("space");
    ui.shows("1 selected");
    key("Down");
    key("Return");
    ui.shows("2 selected");
    key("space");
    ui.shows("1 selected");
    key("space");
    ui.shows("2 selected");
    assert_eq!(ui.checked(), 2);
    assert!(bar.is_sensitive());
    ui.picture("browse-chosen");
    ui.resize(360);
    ui.picture("browse-chosen-360");
    ui.resize(480);

    // Tab leaves the list, to the button; Shift+Tab goes back to the same row.
    let row = ui.focused().expect("a row");
    assert!(row.is_ancestor(&list), "{row:?}");
    let button = bar.clone().upcast::<gtk::Widget>();
    key("Tab");
    assert_eq!(ui.focused(), Some(button.clone()));
    key_with("shift", "Tab");
    assert_eq!(ui.focused(), Some(row.clone()));
    // Backwards it leaves the list too, and does not step through the rows.
    key_with("shift", "Tab");
    let before = ui.focused().expect("focus");
    assert!(before != list && !before.is_ancestor(&list), "{before:?}");
    key("Tab");
    assert!(ui.focused().is_some_and(|w| w.is_ancestor(&list)));
    key("Tab");
    assert_eq!(ui.focused(), Some(button));

    // Copy the two, by keyboard.
    let inbox = PathBuf::from(pc.daemon.settings().file_folder);
    let chosen: Vec<String> = names[2..4].to_vec();
    key("space");
    ui.shows("Received 2 files from Anna's phone");
    for name in &chosen {
        let (from, to) = (docs.join(name), inbox.join(name));
        assert!(
            std::fs::read(from).unwrap() == std::fs::read(to).unwrap(),
            "copied"
        );
    }
    ui.shows("0 selected");
    assert_eq!(ui.checked(), 0);
    ui.picture("browse-copied");
    // The button is off now: the focus is back in the list, and "back" works at once.
    let focus = ui.focused().expect("focus after the copy");
    assert!(focus.is_ancestor(&list), "{focus:?}");
    key_with("alt", "Left");
    wait("back", || ui.window.folder_depth() == 1);
    pump(Duration::from_millis(300));
    ui.tap("Docs");
    ui.listed(5);
    ui.no_toast("Received 2 files");
    ui.no_toast("Copying 2 files");

    // Thousands of files: rows only for what is seen.
    ui.up();
    ui.tap("Big");
    ui.listed(BIG);
    let rows = ui.widgets::<gtk::CheckButton>().len();
    assert!(rows < 500, "{rows} rows");
    ui.picture("browse-big");
    let (list, _) = ui.window.folder_list().unwrap();
    let last = u32::try_from(BIG - 1).unwrap();
    list.scroll_to(last, gtk::ListScrollFlags::FOCUS, None);
    ui.shows("geheim-4999.dat");
    // The row can be drawn a moment before it has the focus that the key goes to.
    wait("the focus on the last row", || {
        ui.focused().is_some_and(|row| {
            let labels = ui.widgets::<gtk::Label>();
            labels
                .iter()
                .any(|l| l.label() == "geheim-4999.dat" && l.is_ancestor(&row))
        })
    });
    // On a busy machine the virtual keyboard's key can get lost: once more then.
    key("space");
    if !ui.has_text("1 selected") {
        pump(Duration::from_secs(3));
        if ui.has_text("0 selected") {
            key("space");
        }
    }
    ui.shows("1 selected");
    assert!(ui.widgets::<gtk::CheckButton>().len() < 500);
    ui.picture("browse-big-end");

    states(ui);

    // Turned off there while the page is open; and on again.
    ui.up();
    ui.tap("Docs");
    ui.listed(5);
    phone_may_be_looked_at(false);
    ui.shows("Not shared with this computer");
    // The device's name is escaped where markup is read, and only there.
    ui.shows("Anna&apos;s phone does not let");
    assert!(ui.window.folder_list().unwrap().1.is_empty());
    ui.picture("browse-not-shared");
    ui.resize(360);
    ui.picture("browse-not-shared-360");
    ui.resize(480);
    phone_may_be_looked_at(true);
    ui.listed(5);

    // Removed there: the next look is refused.
    let shared = phone.daemon.core().shared_folders();
    let id = shared.iter().find(|f| f.name == "Docs").unwrap().id;
    assert!(phone.daemon.core().unshare_folder(id));
    ui.tap("sub");
    ui.shows("Not available");
    ui.picture("browse-not-available");

    // The connection is lost.
    daemons.stop(phone);
    ui.shows("Connection lost");
    ui.picture("browse-lost");

    // The settings leave all folder pages.
    WidgetExt::activate_action(ui.window.widget(), "win.settings", None).unwrap();
    wait("settings", || ui.window.settings_loaded());
    assert_eq!(ui.window.folder_depth(), 0);
    assert!(ui.window.open_device().is_none());
    ui.up();

    ui.open("Anna");
    let browse = ui.browse_button();
    wait("offline", || !browse.is_sensitive());
    assert_eq!(ui.reason(), "Browsing works only while it is connected.");
    // Sending still works: the files wait.
    assert!(ui.window.file_rows().expect("file rows").0.is_sensitive());
    ui.scroll_to("Browse files");
    ui.picture("browse-device-offline");

    older(ui);
}

/// The group in the settings: add, refusals, remove.
fn sharing(ui: &Ui, pc: &Running, dir: &Path) {
    ui.press("Share a folder");
    wait("settings", || ui.window.settings_loaded());
    ui.shows("Devices you allow can look through these folders");
    ui.shows("Add folder");
    wait("the focus", || {
        ui.widgets::<adw::ButtonRow>()
            .iter()
            .any(|r| r.title() == "Add folder" && r.is_focus())
    });
    pump(Duration::from_millis(300));
    ui.picture("browse-settings-empty");

    // The home folder cannot be shared: the core's reason.
    ui.window.share_folder(&gio::File::for_path(dir));
    wait("the reason", || {
        ui.window.widget().visible_dialog().is_some()
    });
    ui.shows("The home folder cannot be shared: choose a folder in it.");
    ui.picture("browse-settings-refused");
    ui.close_message();

    // A name that looks like markup.
    let mine = dir.join("geheim <i>mine<i>");
    std::fs::create_dir(&mine).unwrap();
    ui.window.share_folder(&gio::File::for_path(&mine));
    ui.shows("geheim <i>mine<i>");
    wait("shared", || !ui.window.busy());
    assert_eq!(pc.daemon.core().shared_folders().len(), 1);
    ui.scroll_to("Add folder");
    ui.picture("browse-settings");
    ui.resize(360);
    ui.scroll_to("Add folder");
    ui.picture("browse-settings-360");
    ui.resize(480);

    let remove = ui
        .widgets::<gtk::Button>()
        .into_iter()
        .find(|b| b.tooltip_text().is_some_and(|t| t == "Stop sharing"))
        .expect("remove");
    remove.emit_clicked();
    ui.shows("No folders are shared.");
    wait("removed", || {
        !ui.window.busy() && pc.daemon.core().shared_folders().is_empty()
    });
    ui.window.share_folder(&gio::File::for_path(&mine));
    wait("shared again", || {
        !ui.window.busy() && pc.daemon.core().shared_folders().len() == 1
    });

    // The folder goes away; the list is read again after the next try.
    std::fs::remove_dir(&mine).unwrap();
    ui.window.share_folder(&gio::File::for_path(dir));
    wait("the reason", || {
        ui.window.widget().visible_dialog().is_some()
    });
    ui.close_message();
    ui.shows("Not available:");
    ui.picture("browse-settings-unavailable");
    ui.up();
}

/// What loopback does not bring about.
fn states(ui: &Ui) {
    ui.window.inject_listing(None);
    ui.shows("Loading…");
    ui.picture("browse-loading");
    ui.window
        .inject_listing(Some(Err(why("the other device is busy"))));
    ui.shows("Anna's phone is busy");
    ui.shows("Try again");
    // A problem after an empty folder, and the other way round, on the same page.
    let warning = |ui: &Ui| {
        let page = ui.status_page();
        page.paintable().is_none()
            && page.icon_name().as_deref() == Some("dialog-warning-symbolic")
            && ui
                .widgets::<gtk::Image>()
                .iter()
                .any(|i| i.icon_name().as_deref() == Some("dialog-warning-symbolic"))
    };
    assert!(warning(ui));
    ui.picture("browse-busy");
    ui.window.inject_listing(Some(Ok(Listing::default())));
    ui.shows("This folder is empty");
    assert!(ui.status_page().paintable().is_some());
    ui.window
        .inject_listing(Some(Err(why("the other device is busy"))));
    pump(Duration::from_millis(300));
    assert!(warning(ui), "the warning is back");
    let entries = (0..3)
        .map(|i| Entry {
            name: format!("geheim-{i}"),
            size: 1000,
            modified_ms: 1_800_000_000_000,
            ..Entry::default()
        })
        .collect();
    ui.window.inject_listing(Some(Ok(Listing {
        entries,
        more: true,
        left_out: 1,
    })));
    ui.shows("There are more files than can be shown.");
    ui.shows("1 item has a name that cannot be shown.");
    ui.resize(360);
    ui.picture("browse-more-360");
    ui.resize(480);

    // "Try again" asks the device.
    ui.window
        .inject_listing(Some(Err(why("the other device is busy"))));
    ui.press("Try again");
    ui.listed(BIG);
}

/// An older daemon or device: the rows are not there.
fn older(ui: &Ui) {
    let id = ui.window.open_device().unwrap();
    let old = Peer {
        id,
        name: "Anna's phone".into(),
        state: PeerState::Connected,
        browse: Some(false),
        ..Peer::default()
    };
    // A connected device that says nothing about browsing.
    ui.window.inject_peer(old.clone());
    let (browse, may_look) = ui.window.browse_rows().unwrap();
    assert!(!browse.get_visible() && !may_look.is_visible());
    // One that knows it, on an older daemon.
    ui.window.inject_peer(Peer {
        browse: None,
        may_browse: Some(true),
        ..old
    });
    assert!(!browse.get_visible() && !may_look.is_visible());
}

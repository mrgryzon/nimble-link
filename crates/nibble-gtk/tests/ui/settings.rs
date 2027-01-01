// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings and diagnostics pages, against a real daemon and a made-up systemd.

use std::sync::{Arc, Mutex};

use nibble_daemon::daemon::{GrantChanges, SettingsChange};
use nibble_daemon::wheretosync::{Network, NetworkSource};
use nibble_gtk::cause::Cause;
use nibble_gtk::picture::Picture;

use super::*;

/// `org.freedesktop.systemd1` on the private bus, as far as the window uses it.
#[derive(Default)]
struct Systemd {
    known: bool,
    enabled: bool,
    refuse: bool,
    calls: Vec<String>,
    /// `ActiveState` and `ExecMainStatus` of the unit.
    state: (&'static str, i32),
}

const SYSTEMD_XML: &str = r#"<node><interface name="org.freedesktop.systemd1.Manager">
<method name="GetUnitFileState"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
<method name="EnableUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/>
<arg type="b" direction="in"/><arg type="b" direction="out"/><arg type="a(sss)" direction="out"/></method>
<method name="DisableUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/>
<arg type="a(sss)" direction="out"/></method>
<method name="Reload"/>
<method name="LoadUnit"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
</interface></node>"#;

const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit/nibbled_2eservice";
const UNIT_XML: &str = r#"<node>
<interface name="org.freedesktop.systemd1.Unit"><property name="ActiveState" type="s" access="read"/></interface>
<interface name="org.freedesktop.systemd1.Service"><property name="ExecMainStatus" type="i" access="read"/></interface>
</node>"#;

fn fake_systemd() -> Arc<Mutex<Systemd>> {
    let state = Arc::new(Mutex::new(Systemd::default()));
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).unwrap();
    let interface = gio::DBusNodeInfo::for_xml(SYSTEMD_XML)
        .unwrap()
        .lookup_interface("org.freedesktop.systemd1.Manager")
        .unwrap();
    let shared = state.clone();
    bus.register_object("/org/freedesktop/systemd1", &interface)
        .method_call(move |_, _, _, _, method, args, reply| {
            let mut s = shared.lock().unwrap();
            let changes: Vec<(String, String, String)> = Vec::new();
            let units = |i: usize| args.child_value(i).get::<Vec<String>>();
            let flag = |i: usize| args.child_value(i).get::<bool>();
            if method == "LoadUnit" {
                let path = glib::variant::ObjectPath::try_from(UNIT_PATH.to_owned()).unwrap();
                reply.return_value(Some(&(path,).to_variant()));
                return;
            }
            if method != "GetUnitFileState" {
                s.calls.push(method.to_owned());
            }
            if s.refuse {
                reply.return_dbus_error("org.freedesktop.DBus.Error.AccessDenied", "no");
                return;
            }
            let ours = Some(vec!["nibbled.service".to_owned()]);
            match method {
                "GetUnitFileState" if s.known => {
                    let is = if s.enabled { "enabled" } else { "disabled" };
                    reply.return_value(Some(&(is,).to_variant()));
                }
                "EnableUnitFiles" => {
                    assert_eq!(
                        (units(0), flag(1), flag(2)),
                        (ours, Some(false), Some(false))
                    );
                    s.enabled = true;
                    reply.return_value(Some(&(true, changes).to_variant()));
                }
                "DisableUnitFiles" => {
                    assert_eq!((units(0), flag(1)), (ours, Some(false)));
                    s.enabled = false;
                    reply.return_value(Some(&(changes,).to_variant()));
                }
                "Reload" => reply.return_value(None),
                _ => reply.return_dbus_error("org.freedesktop.systemd1.NoSuchUnit", "no unit"),
            }
        })
        .build()
        .unwrap();
    for name in ["Unit", "Service"] {
        let interface = gio::DBusNodeInfo::for_xml(UNIT_XML)
            .unwrap()
            .lookup_interface(&format!("org.freedesktop.systemd1.{name}"))
            .unwrap();
        let shared = state.clone();
        bus.register_object(UNIT_PATH, &interface)
            .property(move |_, _, _, _, property| {
                let (active, status) = shared.lock().unwrap().state;
                match property {
                    "ActiveState" => active.to_variant(),
                    _ => status.to_variant(),
                }
            })
            .build()
            .unwrap();
    }
    let owned = bus
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            Some(&("org.freedesktop.systemd1", 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .unwrap();
    assert_eq!(owned.get::<(u32,)>(), Some((1,)));
    state
}

impl Ui {
    /// The info button about `title`: it takes the keyboard focus, and Enter shows `words`.
    #[track_caller]
    fn explains(&self, title: &str, words: &str) {
        let row: adw::ActionRow = self
            .titled::<adw::ActionRow>(title)
            .unwrap_or_else(|| self.toggle(title).upcast());
        let mut buttons = self.widgets::<gtk::MenuButton>().into_iter();
        let help = buttons
            .find(|b| b.is_ancestor(&row))
            .expect("a help button");
        let shown = || self.texts().iter().any(|t| t.contains(words));
        assert!(!shown());
        let inner = help.first_child().expect("the button inside");
        assert!(inner.grab_focus(), "no keyboard focus");
        crate::browse::key("Return");
        wait(words, shown);
        pump(Duration::from_millis(300));
        // A surface of its own: the picture of the window does not have it.
        let popover = help.popover().expect("a popover");
        let (width, height) = (popover.width(), popover.height());
        assert!(width <= self.window.widget().width(), "{width}");
        let snapshot = gtk::Snapshot::new();
        gtk::WidgetPaintable::new(Some(&popover)).snapshot(
            &snapshot,
            f64::from(width),
            f64::from(height),
        );
        let first = title.split_whitespace().next().unwrap_or_default();
        popover
            .renderer()
            .expect("renderer")
            .render_texture(snapshot.to_node().expect("drawn"), None)
            .save_to_png(self.pictures.join(format!("help-{first}.png")))
            .unwrap();
        crate::browse::key("Escape");
        wait("closed", || !shown());
    }

    fn open_page(&self, action: &str) {
        WidgetExt::activate_action(self.window.widget(), action, None).unwrap();
        pump(Duration::from_millis(400));
    }

    #[track_caller]
    fn open_settings(&self) {
        self.open_page("win.settings");
        wait("the settings", || self.window.settings_loaded());
        pump(Duration::from_millis(300));
    }

    /// The row of the page with this title, if it is shown.
    fn titled<T: IsA<adw::PreferencesRow> + IsA<gtk::Widget>>(&self, title: &str) -> Option<T> {
        self.widgets::<T>()
            .into_iter()
            .find(|r| r.upcast_ref::<adw::PreferencesRow>().title() == title)
    }

    fn toggle(&self, title: &str) -> adw::SwitchRow {
        self.titled(title).expect(title)
    }

    fn field(&self, title: &str) -> adw::EntryRow {
        self.titled(title).expect(title)
    }

    /// Type into an entry and press Enter.
    fn apply(&self, title: &str, text: &str) {
        let row = self.field(title);
        row.set_text(text);
        row.emit_by_name::<()>("apply", &[]);
    }

    /// The toast with this text is shown; close it, as the next one waits for that.
    #[track_caller]
    fn toast(&self, text: &str) {
        wait(text, || self.has_text(text));
        let close = self.widgets::<gtk::Button>().into_iter().find(|b| {
            b.icon_name().as_deref() == Some("window-close-symbolic")
                && std::iter::successors(b.parent(), WidgetExt::parent)
                    .any(|w| w.type_().name() == "AdwToastWidget")
        });
        close.expect("the toast's button").emit_clicked();
        wait("the toast is gone", || !self.has_text(text));
    }

    #[track_caller]
    fn idle(&self) {
        wait("the calls are done", || !self.window.busy());
        pump(Duration::from_millis(300));
    }

    #[track_caller]
    fn because(&self, what: &str, want: impl Fn(&Cause) -> bool) {
        wait(what, || self.window.cause().is_some_and(|c| want(&c)));
        pump(Duration::from_millis(300));
    }
}

const NAME: &str = "Device name";
const SIZE: &str = "Largest text to send (KiB)";
const STARTUP: &str = "Start with your session";

pub(super) fn settings(scene: &Scene) {
    let Scene {
        ui,
        daemons,
        app,
        dir,
    } = scene;
    for action in ["win.settings", "win.diagnostics"] {
        assert!(!app.accels_for_action(action).is_empty(), "{action}");
    }
    let pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let settings = || pc.daemon.settings();

    ui.open_settings();
    assert_eq!(ui.field(NAME).text(), "This PC");
    assert_eq!(ui.field(SIZE).text(), "1024");
    assert!(!ui.toggle("Sync passwords").is_active(), "off by default");
    // What must be known before choosing is on the row; the rest is one key press away.
    assert_eq!(
        ui.toggle("Sync passwords").subtitle().unwrap_or_default(),
        "They then lie in the clipboard of the other devices."
    );
    ui.explains(
        "Sync passwords",
        "they are sent encrypted to the devices that have “Send passwords” turned on",
    );
    assert!(
        !ui.toggle("Sync passwords").is_active(),
        "asking is not choosing"
    );
    ui.explains(
        "Stay off after “Stop sharing”",
        "it stays off until you press “Allow again”",
    );
    assert!(ui.toggle("Notifications").is_active());
    // No systemd on this bus.
    assert!(ui.titled::<adw::SwitchRow>(STARTUP).is_none());
    ui.picture("settings");
    ui.resize_to(360, 1150);
    ui.picture("settings-360-full");
    ui.resize(480);

    // The name.
    ui.apply(NAME, "  Desk PC ");
    wait("the daemon has it", || settings().name == "Desk PC");
    ui.idle();
    assert_eq!(ui.field(NAME).text(), "Desk PC");
    ui.apply(NAME, &"é".repeat(33));
    ui.toast("The name is too long: 64 letters at most, fewer with accents or emoji.");
    assert_eq!(ui.field(NAME).text(), "Desk PC");
    ui.apply(NAME, "  ");
    ui.toast("Enter a name.");
    assert_eq!(ui.field(NAME).text(), "Desk PC");
    assert_eq!(settings().name, "Desk PC");
    // Typing alone sends nothing.
    ui.field(NAME).set_text("half a na");
    pump(Duration::from_millis(500));
    assert_eq!(settings().name, "Desk PC");
    assert_eq!(ui.field(NAME).text(), "half a na", "nothing overwrote it");

    // The size limit.
    ui.apply(SIZE, "64");
    wait("the daemon has it", || settings().text_cap_bytes == 65_536);
    ui.idle();
    for bad in ["0", "1025", "much"] {
        ui.apply(SIZE, bad);
        ui.toast("Enter a whole number from 1 to 1024.");
        assert_eq!(ui.field(SIZE).text(), "64", "{bad}");
    }
    assert_eq!(settings().text_cap_bytes, 65_536);

    // Images: on by default.
    let images = ui.toggle("Sync images");
    assert!(images.is_active() && settings().sync_images);
    images.set_active(false);
    wait("off", || !settings().sync_images);
    ui.idle();
    images.set_active(true);
    wait("on", || settings().sync_images);
    ui.idle();

    // Passwords: turning on asks first.
    let passwords = ui.toggle("Sync passwords");
    let question = || ui.window.widget().visible_dialog();
    passwords.set_active(true);
    wait("the question", || question().is_some());
    pump(Duration::from_millis(300));
    let dialog = question().unwrap().downcast::<adw::AlertDialog>().unwrap();
    assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
    assert_eq!(dialog.close_response(), "cancel");
    ui.picture("settings-passwords");
    ui.resize(360);
    ui.picture("settings-passwords-360");
    ui.resize(480);
    assert!(!settings().sync_sensitive, "nothing before the answer");
    ui.press("Cancel");
    wait("closed", || question().is_none());
    ui.idle();
    assert!(!passwords.is_active() && !settings().sync_sensitive);
    passwords.set_active(true);
    wait("the question", || question().is_some());
    pump(Duration::from_millis(300));
    ui.press("Turn On");
    wait("on", || settings().sync_sensitive && question().is_none());
    ui.idle();
    assert!(passwords.is_active());
    passwords.set_active(false);
    assert!(question().is_none(), "turning off asks nothing");
    wait("off", || !settings().sync_sensitive);
    ui.idle();

    let preview = ui.toggle("Show the text in notifications");
    assert!(
        preview.is_active() && settings().notification_text,
        "the default"
    );
    preview.set_active(false);
    wait("off", || !settings().notification_text);
    ui.idle();

    // The last wish counts.
    let notifications = ui.toggle("Notifications");
    for on in [false, true, false] {
        notifications.set_active(on);
    }
    settle(ui, &notifications, false);
    assert!(!settings().notifications);
    assert!(!preview.is_sensitive(), "nothing to show text in");

    let stay = ui.toggle("Stay off after “Stop sharing”");
    assert!(!stay.is_active() && !settings().stay_stopped, "the default");
    stay.set_active(true);
    settle(ui, &stay, true);
    assert!(settings().stay_stopped);

    // A refused change: back to what is true, and a word about it.
    deny(dir, Some("SetSettings"));
    let tray = ui.toggle("Tray icon");
    tray.set_active(false);
    ui.toast("That did not work");
    ui.idle();
    assert!(tray.is_active() && settings().tray);
    ui.apply(NAME, "Other");
    ui.toast("That did not work");
    ui.idle();
    assert_eq!(ui.field(NAME).text(), "Desk PC");
    deny(dir, None);

    // Advanced.
    let advanced: adw::ExpanderRow = ui.titled("Advanced").unwrap();
    advanced.set_expanded(true);
    pump(Duration::from_millis(500));
    let method: adw::ComboRow = ui.titled("Clipboard method").unwrap();
    // The fake backend of this test is not among the choices.
    method.set_selected(5);
    wait("turned off", || settings().backend == "none");
    ui.idle();
    ui.resize_to(480, 1150);
    ui.picture("settings-advanced");
    ui.resize(480);

    // The daemon goes, with the question open.
    ui.toggle("Sync passwords").set_active(true);
    wait("the question", || question().is_some());
    daemons.stop(pc);
    wait("gone", || {
        ui.window.view() == View::NotRunning && question().is_none()
    });
    assert!(!ui.window.settings_loaded(), "the page closed");
    pump(Duration::from_millis(300));
    assert!(ui.titled::<adw::EntryRow>(NAME).is_none());

    autostart(scene);
}

fn autostart(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    let systemd = fake_systemd();
    let _pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let enabled = || systemd.lock().unwrap().enabled;
    let calls = || std::mem::take(&mut systemd.lock().unwrap().calls);
    let reopen = || {
        if ui.window.settings_loaded() {
            ui.back();
            wait("closed", || !ui.window.settings_loaded());
        }
        ui.open_settings();
        pump(Duration::from_millis(500));
    };

    // No such unit: no switch.
    reopen();
    assert!(ui.titled::<adw::SwitchRow>(STARTUP).is_none());

    systemd.lock().unwrap().known = true;
    reopen();
    let startup = ui.toggle(STARTUP);
    assert!(!startup.is_active());
    startup.set_active(true);
    wait("enabled", enabled);
    ui.idle();
    assert_eq!(calls(), ["EnableUnitFiles", "Reload"]);
    startup.grab_focus();
    pump(Duration::from_millis(500));
    ui.picture("settings-startup");
    for on in [false, true, false] {
        startup.set_active(on);
    }
    settle(ui, &startup, false);
    assert!(!enabled());
    calls();

    systemd.lock().unwrap().refuse = true;
    startup.set_active(true);
    ui.toast("That did not work");
    ui.idle();
    assert!(!enabled());
    systemd.lock().unwrap().refuse = false;
    calls();

    // The packaged autostart entry would start the daemon anyway.
    let entry = dir.join("xdg/autostart");
    std::fs::create_dir_all(&entry).unwrap();
    std::fs::write(entry.join("nibbled.desktop"), "[Desktop Entry]\n").unwrap();
    reopen();
    assert!(ui.titled::<adw::SwitchRow>(STARTUP).is_none());
    assert!(calls().is_empty());
}

/// The daemon is not on the bus, and systemd knows why.
pub(super) fn unit_state(scene: &Scene) {
    let Scene { ui, daemons, .. } = scene;
    let systemd = fake_systemd();
    let set = |active, status| systemd.lock().unwrap().state = (active, status);
    let start = |want: View| {
        ui.window.start_button().emit_clicked();
        wait("the start is over", || {
            ui.window.start_button().is_sensitive() && ui.window.view() == want
        });
        pump(Duration::from_millis(300));
    };
    wait("not running", || ui.window.view() == View::NotRunning);

    // Waiting for the keyring's prompt is no failure, though the bus gave up.
    set("activating", 0);
    wait("starting", || ui.window.view() == View::Activating);
    assert!(!ui.window.start_button().is_visible());
    assert_eq!(ui.window.note(), None);
    assert_eq!(ui.window.unavailable_picture(), Some(Picture::Waiting));
    ui.picture("waiting-for-keyring");

    // It gave up, which the window notices by itself.
    set("failed", 78);
    wait("no identity", || ui.window.view() == View::NoIdentity);
    assert!(ui.window.start_button().is_visible());
    assert!(
        ui.texts().iter().any(|t| t.contains("keyring")),
        "{:?}",
        ui.texts()
    );
    assert_eq!(ui.window.unavailable_picture(), Some(Picture::Attention));
    ui.picture("keyring");
    // "Start" while it stays locked says the same, not that starting does not work.
    start(View::NoIdentity);
    assert_eq!(ui.window.note(), None);

    // Any other failure is as before.
    set("failed", 1);
    wait("not running", || ui.window.view() == View::NotRunning);
    ui.window.start_button().emit_clicked();
    wait("the start fails", || ui.window.note().is_some());

    let _pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
}

pub(super) fn diagnostics(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    wait("not running", || ui.window.view() == View::NotRunning);
    ui.open_page("win.diagnostics");
    ui.because("no daemon", |c| *c == Cause::NotRunning);
    const WRONG: &str = "Why is it not syncing?";
    let check = || {
        ui.widgets::<gtk::Image>()
            .iter()
            .any(|i| i.icon_name().as_deref() == Some("object-select-symbolic"))
    };
    assert!(ui.has_text(WRONG) && !check());
    ui.picture("diagnostics-not-running");

    let pc = daemons.start("pc", "This PC", true);
    ui.because("no devices", |c| *c == Cause::NoDevices);
    let port = pc.daemon.diagnostics().listening_port.to_string();
    assert!(ui.has_text(&port), "{:?}", ui.texts());
    assert!(ui.has_text("fake"));
    // The first copy button is the port's.
    let copy = ui
        .widgets::<gtk::Button>()
        .into_iter()
        .find(|b| b.tooltip_text().as_deref() == Some("Copy"))
        .expect("a copy button");
    ui.after_input(|| copy.emit_clicked());
    assert_eq!(crate::pairing::pasted(), Some(port));

    pc.daemon.set_paused(true).unwrap();
    ui.because("paused", |c| *c == Cause::Paused);
    pc.daemon.set_paused(false).unwrap();

    let phone = daemons.start("phone", HOSTILE, false);
    daemons.pair(&pc, &phone);
    ui.because("fine", |c| matches!(c, Cause::Fine { .. }));
    ui.assert_no_markup(1);
    // No question when all is well: a calm row with a check mark.
    assert!(ui.has_text("Everything looks fine"));
    assert!(!ui.has_text(WRONG) && check());
    ui.picture("diagnostics-fine");
    ui.resize_to(360, 1150);
    ui.picture("diagnostics-fine-360-full");
    ui.resize(480);

    let grants = |send: bool| GrantChanges {
        send: Some(send.into()),
        ..GrantChanges::default()
    };
    let peer = pc.daemon.core().peers().remove(0).id;
    pc.daemon.set_peer_grants(&peer, grants(false)).unwrap();
    ui.because("sending off", |c| {
        *c == Cause::Off {
            send: true,
            receive: false,
        }
    });
    pc.daemon.set_peer_grants(&peer, grants(true)).unwrap();
    daemons.stop(phone);
    ui.because("nobody there", |c| *c == Cause::NoneConnected);
    assert!(ui.has_text(WRONG) && !check());
    ui.picture("diagnostics-offline");

    let backend = |name| {
        let change = SettingsChange {
            backend: Some(name),
            ..SettingsChange::default()
        };
        let _guard = daemons.runtime.enter();
        pc.daemon.set_settings(change).unwrap();
    };
    let gnome = || ui.texts().iter().any(|t| t.contains("Remote Interaction"));
    let retry = || ui.has_text("Try again");
    // There is no X server.
    backend(BackendChoice::X11);
    ui.because("no clipboard", |c| {
        matches!(c, Cause::ClipboardUnavailable { portal: false, .. })
    });
    wait("the button", retry);
    assert!(!gnome(), "only GNOME's way has GNOME's words");
    ui.picture("diagnostics-unavailable");
    deny(dir, Some("RetryBackend"));
    ui.press("Try again");
    ui.toast("That did not work");
    deny(dir, None);
    wait("the button", retry);
    ui.press("Try again");
    pump(Duration::from_millis(500));
    assert!(!ui.has_text("That did not work"));

    // There is no portal on this bus.
    backend(BackendChoice::Portal);
    wait("GNOME's words before trying again", || gnome() && retry());
    ui.resize_to(360, 900);
    ui.picture("diagnostics-portal-360");
    ui.resize(480);

    backend(BackendChoice::None);
    ui.because("off", |c| *c == Cause::ClipboardOff { in_settings: true });
    assert!(!retry() && !gnome());

    daemons.stop(pc);
    ui.because("gone again", |c| *c == Cause::NotRunning);
}

/// "Where to sync": the choice, the list, and what the other pages say while silent. The
/// networks are made up.
pub(super) fn where_to_sync(scene: &Scene) {
    let Scene { ui, daemons, .. } = scene;
    let here = Arc::new(Mutex::new(("wifi:01", "<b>x</b> Home")));
    let source = {
        let here = here.clone();
        NetworkSource(Arc::new(move || {
            let (id, name) = *here.lock().unwrap();
            vec![Network {
                id: id.into(),
                name: name.into(),
                interface: "test0".into(),
            }]
        }))
    };
    let options = Options {
        networks: source,
        ..daemons.options("pc", "This PC", true, BackendChoice::Fake)
    };
    let pc = daemons.start_daemon(options, None);
    wait("running", || ui.window.view() == View::Running);
    let silent = |want: &str| wait(want, || pc.daemon.silent_reason() == want);
    let choose = |title: &str| {
        let row: adw::ActionRow = ui.titled(title).expect(title);
        assert!(WidgetExt::activate(&row));
        ui.idle();
    };
    let list = || {
        ui.widgets::<adw::PreferencesGroup>()
            .iter()
            .any(|g| g.title() == "Networks")
    };
    let remove = || {
        ui.widgets::<gtk::Button>()
            .into_iter()
            .find(|b| b.tooltip_text().as_deref() == Some("Remove"))
    };
    let pop = || {
        let header = ui.widgets::<adw::HeaderBar>();
        let last = header.last().expect("header bar");
        WidgetExt::activate_action(last, "navigation.pop", None).unwrap();
        pump(Duration::from_millis(500));
    };

    ui.open_settings();
    assert!(ui.titled::<adw::ActionRow>("Every network").is_some());
    assert!(!list());
    ui.resize_to(360, 1150);
    ui.picture("where-every");
    // The warning about the second choice is on its row, the rest behind the info button.
    let found: adw::ActionRow = ui.titled("Where a paired device is found").unwrap();
    assert!(found.subtitle().unwrap().contains("never find each other"));
    ui.explains(
        "Where a paired device is found",
        "which shows that Nibble Link is here, not who you are",
    );
    assert_eq!(
        pc.daemon.settings().sync_on,
        "every",
        "asking is not choosing"
    );

    choose("Chosen networks");
    silent("network-not-chosen");
    wait("the current network", || ui.has_text("Add this network"));
    assert!(
        ui.texts()
            .iter()
            .any(|t| t.starts_with("No network is in the list")),
        "{:?}",
        ui.texts()
    );
    ui.assert_no_markup(1);
    ui.picture("where-chosen-empty");
    ui.press("Add this network");
    silent("");
    wait("listed", || remove().is_some());
    assert!(ui.has_text("Connected, in your list"));
    ui.picture("where-chosen-listed");
    ui.resize(480);

    // Another network: the main page and Diagnostics say why nothing happens.
    pop();
    *here.lock().unwrap() = ("wifi:02", "Cafe");
    silent("network-not-chosen");
    let notice = "This network is not chosen";
    wait("the notice", || {
        ui.window.silent().as_deref() == Some(notice)
    });
    assert_eq!(ui.status(), notice);
    ui.picture("main-silent-network");
    ui.open_page("win.diagnostics");
    ui.because("silent", |c| {
        *c == Cause::Silent {
            why: "network-not-chosen".into(),
        } || *c == Cause::NoDevices
    });
    pop();

    // The notice leads to the settings; the list still has the other network.
    ui.press("Where to sync");
    wait("the settings", || ui.window.settings_loaded());
    wait("both networks", || {
        ui.has_text("In your list, not connected")
    });
    ui.resize_to(360, 1150);
    ui.picture("where-chosen-elsewhere");
    remove().expect("remove").emit_clicked();
    wait("removed", || remove().is_none());
    choose("Where a paired device is found");
    silent("waiting-for-device");
    assert!(!list());
    assert!(
        ui.texts()
            .iter()
            .any(|t| t.contains("they never find each other"))
    );
    ui.picture("where-found");
    ui.resize(480);
    pop();
    wait("the notice", || {
        ui.window.silent().as_deref() == Some("Waiting for a paired device")
    });
    ui.picture("main-silent-waiting");

    ui.open_settings();
    choose("Every network");
    silent("");
    pop();
    wait("no notice", || ui.window.silent().is_none());
    daemons.stop(pc);
}

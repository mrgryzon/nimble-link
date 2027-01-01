// SPDX-License-Identifier: GPL-3.0-or-later
//! "Add device" with an 8-digit code, on both sides. No mDNS: the other daemon is dialed by
//! its loopback address, and the list is filled as the daemon's signals would.

use std::sync::{Arc, Mutex};

use nibble_gtk::client::{FoundDevice, Kind};
use nibble_gtk::pairing::Step;

use super::*;

/// Codes are secrets too: the outer process searches the logs for them.
fn note(dir: &Path, code: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(SECRETS))
        .unwrap();
    let plain = code.replace(' ', "");
    std::io::Write::write_all(&mut file, format!("{code}\n{plain}\n").as_bytes()).unwrap();
}

fn wrong(code: &str) -> String {
    let mut digits: Vec<char> = code.chars().collect();
    let last = digits.pop().unwrap().to_digit(10).unwrap();
    digits.push(char::from_digit((last + 1) % 10, 10).unwrap());
    digits.into_iter().collect()
}

/// The method calls about finding devices, as the bus sees them.
fn watch_finding() -> (gio::DBusConnection, Arc<Mutex<Vec<String>>>) {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    let bus = gio::DBusConnection::for_address_sync(
        &address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap();
    bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Monitoring",
        "BecomeMonitor",
        Some(&(Vec::<String>::new(), 0u32).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    bus.add_filter(move |_, message, _| {
        if let Some(member) = message.member()
            && member.ends_with("FindingDevices")
        {
            sink.lock().unwrap().push(member.to_string());
        }
        // A monitor must not answer.
        None
    });
    (bus, seen)
}

#[track_caller]
fn finding(seen: &Mutex<Vec<String>>, expected: &[&str]) {
    wait("the calls about finding", || {
        seen.lock().unwrap().len() >= expected.len()
    });
    pump(Duration::from_millis(300));
    assert_eq!(*seen.lock().unwrap(), expected);
}

impl Ui {
    #[track_caller]
    fn at(&self, what: &str, step: impl Fn(&Step) -> bool) {
        wait(what, || {
            self.window.pairing_step().as_ref().is_some_and(&step)
        });
        pump(Duration::from_millis(300));
    }

    /// Our 8-digit code on the screen.
    fn digits(&self) -> String {
        self.texts()
            .into_iter()
            .find(|t| t.len() == 9 && t.chars().filter(char::is_ascii_digit).count() == 8)
            .expect("a code")
    }

    fn typed_field(&self, title: &str) -> adw::EntryRow {
        let rows = self.widgets::<adw::EntryRow>().into_iter();
        let mut named = rows.filter(|r| r.title() == title);
        named.next().unwrap_or_else(|| panic!("no field {title}"))
    }

    fn found(&self, title: &str) -> Vec<adw::ActionRow> {
        let rows = self.widgets::<adw::ActionRow>().into_iter();
        let dialog_rows = rows.filter(|r| r.ancestor(adw::Dialog::static_type()).is_some());
        dialog_rows.filter(|r| r.title() == title).collect()
    }

    /// Activate a row of the list, as a click or Enter does.
    fn pick(&self, row: &adw::ActionRow) {
        assert!(WidgetExt::activate(row));
        pump(Duration::from_millis(300));
    }

    #[track_caller]
    fn has_focus(&self, row: &adw::EntryRow) {
        let focus = gtk::prelude::GtkWindowExt::focus(self.window.widget()).expect("focus");
        assert!(focus.is_ancestor(row), "focus is on {focus:?}");
    }

    fn pair_button(&self) -> Option<gtk::Button> {
        let buttons = self.widgets::<gtk::Button>().into_iter();
        let mut named = buttons.filter(|b| b.label().as_deref() == Some("Pair"));
        named.next()
    }

    /// Type a code as a user would, and press "Pair".
    fn send_code(&self, typed: &str) {
        self.typed_field("8-digit code").set_text(typed);
        pump(Duration::from_millis(100));
        assert!(self.pair_button().expect("Pair").is_sensitive());
        self.press("Pair");
    }

    /// Text half as large again, as the desktop's setting does it.
    fn large_text(&self, on: bool) {
        gtk::Settings::default()
            .unwrap()
            .set_gtk_xft_dpi(if on { 144 * 1024 } else { 96 * 1024 });
        pump(Duration::from_millis(300));
    }
}

const SENTENCE: &str = "On the other device, choose “Add device”, then “Enter 8-digit code” (on a PC: “Enter code from another device”).";
const ENTER: &str = "Enter code from another device";
const RENEWED: &str = "Someone entered a wrong code. This is a new one.";

/// Our code: shown, renewed after wrong ones, locked, and used.
pub(super) fn show(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    let pc = daemons.start("pc2", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let phone = daemons.start("phone2", "Anna's phone", false);
    let numbered = |s: &Step| matches!(s, Step::Numeric { .. });

    ui.add_device();
    ui.code();
    ui.picture("pair-qr-with-codes");
    ui.press("Show 8-digit code");
    ui.at("our digits", numbered);
    let code = ui.digits();
    note(dir, &code);
    let address = pc.daemon.listening_addresses().remove(0);
    for text in [
        SENTENCE,
        "This device is shown as This PC",
        &format!("Its address: {address}"),
    ] {
        assert!(ui.has_text(text), "{text}: {:?}", ui.texts());
    }
    assert!(!ui.has_text(RENEWED));
    assert!(ui.texts().iter().any(|t| t.starts_with("Valid for ")));
    ui.picture("pair-number");
    ui.large_text(true);
    ui.resize(360);
    ui.picture("pair-number-large-360");
    ui.large_text(false);
    ui.resize(480);

    // To the QR code and back: each is a new window, and neither change is a failure.
    ui.press("Show QR code");
    ui.code();
    assert!(!ui.texts().contains(&code), "the code is gone");
    ui.press("Show 8-digit code");
    ui.at("digits again", numbered);
    pump(Duration::from_millis(500));
    assert!(matches!(ui.step(), Step::Numeric { renewed: false }));

    let attempt = |code: &str| {
        let _guard = daemons.runtime.enter();
        phone
            .daemon
            .pair_from_code(std::slice::from_ref(&address), code)
            .expect("an attempt starts");
    };
    let mut code = ui.digits();
    note(dir, &code);
    for n in 0..2 {
        attempt(&wrong(&code));
        wait("a new code", || ui.has_text(RENEWED) && !ui.has_text(&code));
        code = ui.digits();
        note(dir, &code);
        assert!(matches!(ui.step(), Step::Numeric { renewed: true }));
        if n == 0 {
            ui.picture("pair-number-renewed");
        }
        pump(Duration::from_millis(500));
    }
    attempt(&wrong(&code));
    let counting = |s: &Step| matches!(s, Step::Locked { until: Some(_) });
    ui.at("locked", counting);
    let waits = || {
        let texts = ui.texts().into_iter();
        let mut lines = texts.filter_map(|t| {
            let n = t.strip_prefix("Too many wrong codes. You can show a new code in ")?;
            n.strip_suffix(" s")?.parse::<u32>().ok()
        });
        lines.next().expect("a countdown")
    };
    let first = waits();
    assert!((20..=30).contains(&first), "{first}");
    pump(Duration::from_millis(1200));
    assert!(waits() < first, "it counts down");
    assert!(!ui.has_text("Show 8-digit code"), "no new code yet");
    ui.picture("pair-locked");

    // The QR code works at once; asking for digits again shows the wait.
    ui.press("Show QR code");
    ui.code();
    ui.press("Show 8-digit code");
    ui.at("still locked", counting);
    assert!(waits() < first);

    // A successful pairing ends the lockout: by the QR code, then by digits.
    ui.press("Show QR code");
    ui.code();
    let tablet = daemons.start("tablet", "Tablet", false);
    ui.after_input(|| ui.press("Copy link"));
    let link = super::pairing::pasted().expect("a link");
    {
        let _guard = daemons.runtime.enter();
        tablet.daemon.pair_from_link(&link).unwrap();
    }
    ui.at("paired by link", |s| matches!(s, Step::Paired(_)));
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());
    ui.add_device();
    ui.code();
    ui.press("Show 8-digit code");
    ui.at("digits after the lockout", numbered);
    let code = ui.digits();
    note(dir, &code);
    attempt(&code);
    ui.at("paired", |s| matches!(s, Step::Paired(p) if p.confirmed));
    assert!(ui.has_text("Paired with Anna's phone"));
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());

    // Closing the dialog closes the window in the daemon.
    let (_bus, seen) = super::pairing::watch_pairing();
    ui.add_device();
    ui.code();
    ui.press("Show 8-digit code");
    ui.at("digits", numbered);
    note(dir, &ui.digits());
    let before = super::pairing::cancelled(&seen);
    ui.close_dialog();
    wait("the window is closed", || {
        super::pairing::cancelled(&seen) == before + 1
    });
    daemons.stop(tablet);
    daemons.stop(phone);
    daemons.stop(pc);
}

/// Their code: picked from the list or typed by address.
pub(super) fn enter(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    let (_bus, seen) = watch_finding();
    let pc = daemons.start("pc2", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let laptop = daemons.start("laptop2", "Laptop", false);
    let shows = |daemon: &Running| {
        let code = {
            let _guard = daemons.runtime.enter();
            let (code, _) = daemons
                .runtime
                .block_on(daemon.daemon.open_pairing_window(None, true))
                .expect("a code window");
            code.to_string()
        };
        note(dir, &code);
        code
    };
    let find = |s: &Step| matches!(s, Step::Find { busy: None, .. });
    let failed = |words: &str| {
        wait(words, || ui.has_text(words));
        pump(Duration::from_millis(300));
    };
    const EMPTY: &str = "On the other device, choose Add device (on a phone, then Show my code), then Show 8-digit code.";
    const MANUAL: &str = "Not in the list? Enter its address";
    const WRONG: &str = "Wrong code. The other device shows a new one now.";
    const GONE: &str = "That device no longer shows a code.";

    ui.add_device();
    ui.code();
    finding(&seen, &[]);
    ui.press(ENTER);
    ui.at("the list", find);
    finding(&seen, &["StartFindingDevices"]);
    assert!(ui.has_text(EMPTY));
    assert!(ui.pair_button().is_none(), "nothing is picked");
    ui.picture("pair-find-empty");

    // Leaving the list ends the search.
    ui.press("Show QR code");
    ui.code();
    finding(&seen, &["StartFindingDevices", "StopFindingDevices"]);
    ui.press(ENTER);
    ui.at("the list again", find);
    finding(
        &seen,
        &[
            "StartFindingDevices",
            "StopFindingDevices",
            "StartFindingDevices",
        ],
    );

    let address = laptop.daemon.listening_addresses().remove(0);
    let device = |id: &str, name: &str, kind, address: &str| FoundDevice {
        id: id.into(),
        name: name.into(),
        kind,
        addresses: vec![address.into()],
    };
    ui.window
        .inject_device(device("a", "Work laptop", Kind::Laptop, &address));
    ui.window
        .inject_device(device("b", HOSTILE, Kind::Desktop, "192.0.2.1:54650"));
    pump(Duration::from_millis(300));
    // One device found is not picked by itself.
    assert!(ui.pair_button().is_none());
    ui.window
        .inject_device(device("c", HOSTILE, Kind::Phone, "192.0.2.2:54650"));
    pump(Duration::from_millis(300));
    assert!(!ui.has_text(EMPTY));
    ui.assert_no_markup(2);
    let twins: Vec<String> = ui
        .widgets::<adw::ActionRow>()
        .iter()
        .filter(|r| r.title().contains("<b>x</b>"))
        .map(|r| {
            assert!(!r.uses_markup());
            assert_eq!(r.title_lines(), 1);
            r.subtitle().unwrap_or_default().into()
        })
        .collect();
    assert_eq!(
        twins,
        ["Computer · 192.0.2.1:54650", "Phone · 192.0.2.2:54650"]
    );
    assert_eq!(
        ui.found("Work laptop")[0].subtitle().unwrap_or_default(),
        "Laptop",
        "no address unless the name is taken twice"
    );
    ui.picture("pair-find");

    // Pick one: the field has the focus, and takes a pasted code with a dash.
    ui.pick(&ui.found("Work laptop")[0]);
    let field = ui.typed_field("8-digit code");
    ui.has_focus(&field);
    assert!(!ui.pair_button().unwrap().is_sensitive());
    field.set_text("1234-567");
    pump(Duration::from_millis(100));
    assert_eq!(field.text(), "1234 567");
    assert!(!ui.pair_button().unwrap().is_sensitive());
    field.set_text("");

    let code = shows(&laptop);
    let typed = wrong(&code);
    note(dir, &typed);
    ui.send_code(&typed);
    assert_eq!(field.text(), "", "cleared at once");
    failed(WRONG);
    ui.at("the list", find);
    assert_eq!(field.text(), "");
    ui.has_focus(&field);
    ui.picture("pair-code-wrong");
    ui.large_text(true);
    ui.resize(360);
    ui.picture("pair-code-wrong-large-360");
    ui.large_text(false);
    ui.resize(480);

    // The device goes: nothing to type for, and it says so.
    ui.window.inject_device_lost("a");
    pump(Duration::from_millis(300));
    assert!(ui.has_text(&format!("{WRONG}\n{GONE}")), "{:?}", ui.texts());
    assert!(ui.pair_button().is_none());
    ui.window
        .inject_device(device("a", "Work laptop", Kind::Laptop, &address));
    pump(Duration::from_millis(300));

    let code = shows(&laptop);
    ui.send_code(&code);
    ui.at("paired", |s| matches!(s, Step::Paired(p) if p.confirmed));
    assert!(ui.has_text("Paired with Laptop"), "{:?}", ui.texts());
    ui.picture("pair-code-success");
    let all = [
        "StartFindingDevices",
        "StopFindingDevices",
        "StartFindingDevices",
        "StopFindingDevices",
    ];
    finding(&seen, &all);
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());

    // By address.
    let other = daemons.start("other", "Other PC", false);
    let address = other.daemon.listening_addresses().remove(0);
    ui.add_device();
    ui.code();
    ui.press(ENTER);
    ui.at("the list", find);
    ui.pick(&ui.found(MANUAL)[0]);
    let typed_address = ui.typed_field("Its address (ip:port)");
    let field = ui.typed_field("8-digit code");
    ui.has_focus(&typed_address);
    let code = shows(&other);
    typed_address.set_text("not an address");
    ui.send_code(&code);
    assert!(ui.has_text("Enter the address as the other device shows it, like 192.0.2.7:54650."));
    assert_ne!(field.text(), "", "nothing was tried");
    ui.picture("pair-code-bad-address");
    typed_address.set_text(&address);
    ui.send_code(&code);
    ui.at("paired by address", |s| matches!(s, Step::Paired(_)));
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());

    // Closing the dialog ends the search.
    ui.add_device();
    ui.code();
    ui.press(ENTER);
    ui.at("the list", find);
    seen.lock().unwrap().clear();
    ui.close_dialog();
    finding(&seen, &["StopFindingDevices"]);
    daemons.stop(other);
    daemons.stop(laptop);
    daemons.stop(pc);
}

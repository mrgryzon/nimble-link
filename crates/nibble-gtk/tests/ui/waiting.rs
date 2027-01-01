// SPDX-License-Identifier: GPL-3.0-or-later
//! Copies that wait on the main page, and "Send clipboard".

use std::sync::{Arc, Mutex};

use nibble_clipboard::FakeBackend;
use nibble_core::{DeviceKind, RecvMode, SendMode};
use nibble_daemon::daemon::{GrantChanges, Running, SettingsChange};
use nibble_daemon::settings::BackendChoice;

use super::devices::Clipboards;
use super::*;

const LONG: &str = "Meeting moved to Thursday at 10.\nBring the <b>printed</b> plan & the keys.\n\
    A line that goes on and on, long enough that a narrow window has to wrap it more than once, \
    and then once more.\nThird\nFourth\nFifth\nSixth\nSeventh line, only seen with \"Show all\"";
const LINK: &str = "https://example.org/a/rather/long/address?with=a&query=that-does-not-end-soon";

/// A daemon with its own clipboard, which the test can copy into.
fn device(daemons: &Daemons, id: &str, name: &str, dbus: bool) -> (Running, FakeBackend) {
    let clipboard = FakeBackend::new();
    let clipboards = Clipboards(Mutex::new(vec![Some(clipboard.clone())]));
    let options = daemons.options(id, name, dbus, BackendChoice::Fake);
    let daemon = daemons.start_daemon(options, Some(Arc::new(clipboards)));
    (daemon, clipboard)
}

/// A picture that decodes: 320x200, one colour.
fn png() -> Vec<u8> {
    let pixels = glib::Bytes::from_owned([0x5bu8, 0x55, 0xc9, 0xff].repeat(320 * 200));
    let texture = gdk::MemoryTexture::new(320, 200, gdk::MemoryFormat::R8g8b8a8, &pixels, 1280);
    texture.save_to_png_bytes().to_vec()
}

fn allow(daemons: &Daemons, daemon: &Running, change: GrantChanges) {
    let _guard = daemons.runtime.enter();
    for peer in daemon.daemon.core().peers() {
        daemon.daemon.set_peer_grants(&peer.id, change).unwrap();
    }
}

pub(super) fn waiting(scene: &Scene) {
    let Scene { ui, daemons, .. } = scene;
    let (pc, clipboard) = device(daemons, "pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    assert!(!ui.window.send_button().is_visible(), "no device yet");
    let (phone, phones) = device(daemons, "phone", "Anna's phone", false);
    let (hostile, hostiles) = device(daemons, "hostile", HOSTILE, false);
    daemons.pair(&pc, &phone);
    daemons.pair(&pc, &hostile);
    wait("connected", || ui.status() == "Syncing with 2 devices");
    wait("can send", || ui.window.send_button().is_sensitive());
    let ask = GrantChanges {
        recv: Some(RecvMode::Ask),
        ..GrantChanges::default()
    };
    allow(daemons, &pc, ask);

    // Two devices, two cards.
    phones.simulate_foreign_copy(LONG);
    wait("one waits", || ui.has_text("Text from Anna's phone"));
    hostiles.simulate_foreign_copy(LINK);
    wait("two wait", || pc.daemon.waiting_clips().len() == 2);
    wait("both shown", || ui.has_text("Open link"));
    assert!(clipboard.writes().is_empty(), "nothing was put there");
    assert!(ui.has_text("Waiting for you"));
    ui.assert_no_markup(1);
    ui.resize_to(480, 900);
    ui.picture("byhand");
    ui.resize_to(360, 1100);
    ui.picture("byhand-360");
    ui.press("Show all");
    wait("opened", || ui.has_text("Show less"));
    pump(Duration::from_millis(300));
    ui.picture("byhand-all-360");
    ui.press("Show less");
    ui.resize_to(480, 900);

    // "Copy" takes that one, which is then on the clipboard and gone from the page.
    ui.press("Copy");
    wait("taken", || pc.daemon.waiting_clips().len() == 1);
    wait("card gone", || {
        ui.widgets::<gtk::Label>()
            .iter()
            .filter(|l| l.label() == "Copy")
            .count()
            == 1
    });
    wait("written", || clipboard.writes().len() == 1);
    ui.picture("byhand-copied");
    ui.press("Discard");
    wait("discarded", || pc.daemon.waiting_clips().is_empty());
    wait("no group", || !ui.has_text("Waiting for you"));
    assert_eq!(clipboard.writes().len(), 1);

    // A picture, and a password, which is never shown.
    for daemon in [&pc, &phone, &hostile] {
        let on = SettingsChange {
            sync_sensitive: Some(true),
            ..SettingsChange::default()
        };
        let grants = GrantChanges {
            send_sensitive: Some(true),
            recv_sensitive: Some(true),
            ..GrantChanges::default()
        };
        {
            let _guard = daemons.runtime.enter();
            daemon.daemon.set_settings(on).unwrap();
        }
        allow(daemons, daemon, grants);
    }
    phones.simulate_copy_mimes(&["image/png"], &png());
    wait("the picture", || ui.has_text("Picture from Anna's phone"));
    hostiles.simulate_sensitive_copy("correct horse battery staple");
    wait("the password", || {
        ui.texts().iter().any(|t| t.starts_with("Password from"))
    });
    let drawn = |p: &gtk::Picture| p.paintable().is_some_and(|i| i.intrinsic_width() == 300);
    assert!(!ui.widgets::<gtk::Picture>().iter().any(drawn));
    ui.press("Show picture");
    wait("the thumbnail", || {
        ui.widgets::<gtk::Picture>().iter().any(drawn)
    });
    // Also where the page has to scroll.
    ui.resize(480);
    let thumbnail = ui.widgets::<gtk::Picture>().into_iter();
    let heights: Vec<i32> = thumbnail
        .filter(|p| p.paintable().is_some_and(|i| i.intrinsic_width() == 300))
        .map(|p| p.height())
        .collect();
    assert!(heights.iter().any(|h| *h >= 180), "{heights:?}");
    assert!(!ui.texts().iter().any(|t| t.contains("horse")));
    assert!(!ui.has_text("Open link"));
    ui.resize_to(360, 1100);
    ui.picture("byhand-picture-password-360");
    ui.resize(480);

    // "Send clipboard" reaches a device that gets copies only by hand.
    let by_hand = GrantChanges {
        send: Some(SendMode::Manual),
        ..GrantChanges::default()
    };
    allow(daemons, &pc, by_hand);
    clipboard.simulate_foreign_copy("sent with the button");
    pump(Duration::from_millis(500));
    assert!(phones.writes().is_empty());
    ui.press("Send clipboard");
    wait("a word about it", || ui.has_text("Clipboard sent"));
    wait("it arrives", || {
        phones
            .writes()
            .iter()
            .any(|w| w.0 == "sent with the button")
    });
    ui.picture("byhand-sent");

    // Nobody to send to: the button says so by being off.
    let never = GrantChanges {
        send: Some(false.into()),
        ..GrantChanges::default()
    };
    allow(daemons, &pc, never);
    wait("off", || !ui.window.send_button().is_sensitive());

    for daemon in [pc, phone, hostile] {
        daemons.stop(daemon);
    }
}

/// The pictures in the README (`docs/screenshots/`), with names and texts made up for it.
pub(super) fn for_the_readme(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    let (pc, _clipboard) = device(daemons, "pc", "Desktop", true);
    wait("running", || ui.window.view() == View::Running);
    let (phone, phones) = device(daemons, "phone", "Phone", false);
    let (laptop, laptops) = device(daemons, "laptop", "Laptop", false);
    for (daemon, kind) in [(&phone, DeviceKind::Phone), (&laptop, DeviceKind::Laptop)] {
        let core = daemon.daemon.core();
        let mut settings = core.settings();
        settings.kind = kind;
        core.set_settings(settings).unwrap();
    }
    daemons.pair(&pc, &phone);
    daemons.pair(&pc, &laptop);
    wait("connected", || ui.status() == "Syncing with 2 devices");
    wait("can send", || ui.window.send_button().is_sensitive());
    ui.resize_to(420, 620);
    ui.picture("readme-main");

    let shared = dir.join("Photos");
    std::fs::create_dir_all(&shared).unwrap();
    {
        let _guard = daemons.runtime.enter();
        phone.daemon.share_folder(shared.to_str().unwrap()).unwrap();
    }
    let browse = GrantChanges {
        browse: Some(true),
        ..GrantChanges::default()
    };
    allow(daemons, &phone, browse);
    ui.open("Phone");
    pump(Duration::from_secs(1));
    ui.resize_to(420, 800);
    ui.picture("readme-device");
    ui.back();

    let ask = GrantChanges {
        recv: Some(RecvMode::Ask),
        ..GrantChanges::default()
    };
    allow(daemons, &pc, ask);
    phones.simulate_foreign_copy("The train leaves at 14:20 from platform 3.");
    wait("one waits", || ui.has_text("Text from Phone"));
    laptops.simulate_foreign_copy("https://example.org/recipes/apple-pie");
    wait("two wait", || ui.has_text("Open link"));
    ui.resize_to(420, 800);
    ui.picture("readme-waiting");
    for daemon in [pc, phone, laptop] {
        daemons.stop(daemon);
    }
}

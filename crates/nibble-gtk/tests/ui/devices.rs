// SPDX-License-Identifier: GPL-3.0-or-later
//! The main page, the device page, and how the window follows the daemon.

use std::sync::{Arc, Mutex};

use nibble_clipboard::{BoxFuture, ClipboardEvent, FakeBackend};
use nibble_daemon::daemon::GrantChanges;
use nibble_daemon::glue::{BackendState, ConnectError, Connected, Connector};
use nibble_daemon::settings::BackendChoice;
use nibble_gtk::client::{Kind, Peer, PeerState, Properties};
use nibble_gtk::picture::Picture;
use nibble_gtk::state::{Bus, Snapshot};

use super::*;

pub(super) fn main_and_device(scene: &Scene) {
    let Scene {
        ui,
        daemons,
        app: _,
        dir,
    } = scene;
    let mark = dir.join("activated");

    // No daemon.
    wait("not running", || ui.window.view() == View::NotRunning);
    pump(Duration::from_millis(500));
    assert!(!mark.exists(), "the window started the daemon by itself");
    assert!(ui.window.start_button().is_visible());
    assert_eq!(ui.window.note(), None);
    assert_eq!(ui.window.unavailable_picture(), Some(Picture::Off));
    ui.picture("not-running");
    ui.window.start_button().emit_clicked();
    wait("the start fails", || ui.window.note().is_some());
    assert!(mark.exists(), "Start asked the bus");
    assert!(ui.window.start_button().is_sensitive());
    ui.picture("start-failed");

    // It comes, without devices.
    let pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    wait("clipboard ready", || ui.status() == "No device connected");
    assert!(ui.window.empty_state_visible());
    assert!(ui.window.sync_row().is_active());
    assert_eq!(ui.window.picture(), Some(Picture::Waiting));
    // The empty state has its own button.
    assert!(ui.window.add_row().is_none());
    ui.picture("empty");
    accent(ui);

    // Two devices pair, one with a hostile name.
    let phone = daemons.start("phone", "Anna's phone", false);
    let hostile = daemons.start("hostile", HOSTILE, false);
    daemons.pair(&pc, &phone);
    daemons.pair(&pc, &hostile);
    wait("both listed and connected", || {
        ui.status() == "Syncing with 2 devices"
    });
    let rows = ui.rows();
    assert_eq!(rows.len(), 2);
    assert!(!ui.window.empty_state_visible());
    assert!(rows[0].0.starts_with("<b>x</b>gnp.exe<span"), "{rows:?}");
    assert!(!rows[0].0.contains(['\n', '\u{202e}']), "{rows:?}");
    assert_eq!(rows[1].0, "Anna's phone");
    assert!(rows.iter().all(|r| r.1 == "Connected"), "{rows:?}");
    assert_eq!(ui.window.picture(), Some(Picture::Linked));
    accent_text(ui);
    add_device_row(ui);
    ui.picture("devices");
    ui.resize(360);
    ui.picture("devices-360");
    ui.resize(480);

    quick_toggles(ui, &pc);
    device_page(ui, daemons, &pc, dir);
}

/// Accent-coloured icons stay readable: darker in the light style, lighter in the dark one.
fn accent_text(ui: &Ui) {
    let tiles = ui.widgets::<gtk::Image>();
    let tile = tiles
        .iter()
        .find(|i| i.has_css_class("nibble-on"))
        .expect("a connected device's icon");
    for (scheme, dark) in [
        (adw::ColorScheme::ForceLight, false),
        (adw::ColorScheme::ForceDark, true),
    ] {
        adw::StyleManager::default().set_color_scheme(scheme);
        pump(Duration::from_millis(300));
        let c = tile.color();
        assert!(c.blue() > c.red() && c.blue() > c.green(), "indigo: {c}");
        let light = 0.2126 * c.red() + 0.7152 * c.green() + 0.0722 * c.blue();
        assert_eq!(light > 0.55, dark, "{c}");
    }
}

/// "Add device" under the list opens the dialog; the header bar has no "+" any more.
fn add_device_row(ui: &Ui) {
    let row = ui.window.add_row().expect("the row");
    assert_eq!(row.title(), "Add device");
    let header = ui.widgets::<gtk::Button>();
    assert!(
        !header
            .iter()
            .any(|b| b.icon_name().as_deref() == Some("list-add-symbolic"))
    );
    assert!(WidgetExt::activate(&row));
    wait("the dialog", || ui.window.pairing_step().is_some());
    ui.window.widget().visible_dialog().unwrap().force_close();
    wait("closed", || ui.window.pairing_step().is_none());
    pump(Duration::from_millis(300));
}

/// Our accent, in the light and the dark style.
fn accent(ui: &Ui) {
    let button = ui.button("Add device");
    for (scheme, fill) in [
        (adw::ColorScheme::ForceLight, [0x5b, 0x55, 0xc9]),
        (adw::ColorScheme::ForceDark, [0x6c, 0x66, 0xdd]),
    ] {
        adw::StyleManager::default().set_color_scheme(scheme);
        pump(Duration::from_millis(300));
        assert_eq!(ui.pixel(&button), fill);
    }
}

pub(super) fn following(scene: &Scene) {
    let Scene {
        ui, daemons, app, ..
    } = scene;
    let pc = daemons.start("pc", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let phone = daemons.start("phone", "Anna's phone", false);
    let hostile = daemons.start("hostile", HOSTILE, false);
    daemons.pair(&pc, &phone);
    daemons.pair(&pc, &hostile);
    wait("both listed and connected", || {
        ui.status() == "Syncing with 2 devices"
    });

    // The switch.
    ui.window.sync_row().set_active(false);
    assert_eq!(ui.window.picture(), Some(Picture::Off), "at once");
    wait("paused", || pc.daemon.paused() && ui.status() == "Paused");
    ui.picture("paused");
    ui.window.sync_row().set_active(true);
    wait("resumed", || {
        !pc.daemon.paused() && ui.status() == "Syncing with 2 devices"
    });
    set_paused_elsewhere(true);
    wait("the switch follows", || {
        !ui.window.sync_row().is_active() && ui.status() == "Paused"
    });
    assert!(pc.daemon.paused(), "the window did not undo it");
    set_paused_elsewhere(false);
    wait("the switch follows back", || {
        ui.window.sync_row().is_active()
    });

    // A device goes offline: its row changes in place and keeps the focus.
    let row = ui.row("Anna");
    row.grab_focus();
    daemons.stop(phone);
    wait("offline", || {
        ui.rows().iter().any(|r| r.1 == "Not connected")
    });
    assert_eq!(ui.status(), "Syncing with 1 device");
    assert_eq!(ui.row("Anna"), row, "the same widget");
    assert_eq!(
        RootExt::focus(ui.window.widget()),
        Some(row.upcast::<gtk::Widget>())
    );
    assert_eq!(ui.window.picture(), Some(Picture::Linked));
    ui.picture("one-offline");
    ui.open("Anna");
    assert!(
        ui.texts().contains(&"Last seen just now".to_owned()),
        "{:?}",
        ui.texts()
    );
    ui.picture("device-offline");
    ui.expand("Details");
    assert!(ui.texts().contains(&"Just now".to_owned()));
    ui.back();

    // The hostile device removes this computer while its page and the question are open.
    ui.open("<b>");
    ui.remove();
    {
        let _guard = daemons.runtime.enter();
        let id = pc.daemon.core().identity().device_id;
        hostile.daemon.unpair(&id).unwrap();
    }
    wait("removed", || ui.rows().len() == 1);
    assert_eq!(ui.window.open_device(), None);
    wait("the question is gone", || {
        ui.window.widget().visible_dialog().is_none()
    });
    assert!(ui.window.banner().is_revealed());
    assert!(
        ui.window
            .banner()
            .title()
            .ends_with("removed this computer")
    );
    pump(Duration::from_millis(300));
    ui.assert_no_markup(1);
    ui.picture("removed-by-peer");
    ui.press("OK");
    assert!(!ui.window.banner().is_revealed());
    daemons.stop(hostile);

    // Donate, in the menu: both links, with the action behind them.
    let menu = ui
        .widgets::<gtk::MenuButton>()
        .into_iter()
        .find_map(|b| b.menu_model())
        .expect("the menu");
    let donate = (0..menu.n_items())
        .find_map(|i| menu.item_link(i, "submenu"))
        .expect("Donate");
    let links: Vec<String> = (0..donate.n_items())
        .map(|i| {
            let action = donate.item_attribute_value(i, "action", None).unwrap();
            assert_eq!(action.str(), Some("win.donate"));
            let url = donate.item_attribute_value(i, "target", None).unwrap();
            url.str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        links,
        [
            "https://github.com/sponsors/mrgryzon",
            "https://ko-fi.com/mrgryzon"
        ]
    );
    let window: &gio::ActionGroup = ui.window.widget().upcast_ref();
    assert!(window.is_action_enabled("donate"));

    // About.
    WidgetExt::activate_action(ui.window.widget(), "win.about", None).unwrap();
    wait("about", || ui.window.widget().visible_dialog().is_some());
    ui.picture("about");
    ui.window.widget().visible_dialog().unwrap().force_close();

    // The daemon goes and comes back.
    daemons.stop(pc);
    wait("gone", || ui.window.view() == View::NotRunning);
    assert_eq!(ui.window.note(), None);
    let pc = daemons.start("pc", "This PC", true);
    wait("back, with the device", || {
        ui.window.view() == View::Running && ui.rows().len() == 1
    });
    assert_eq!(ui.rows()[0].0, "Anna's phone");
    assert_eq!(ui.window.picture(), Some(Picture::Waiting));
    ui.picture("waiting");

    // A window opened while the daemon runs.
    let second = Window::new(app);
    wait("a new window lists the device", || {
        second.view() == View::Running && second.peer_rows().len() == 1
    });
    second.widget().destroy();

    // The daemon goes while a device page and the question are open.
    ui.open("Anna");
    ui.remove();
    daemons.stop(pc);
    wait("gone again", || ui.window.view() == View::NotRunning);
    assert_eq!(ui.window.open_device(), None);
    wait("the question is gone too", || {
        ui.window.widget().visible_dialog().is_none()
    });

    samples(ui);
}

fn quick_toggles(ui: &Ui, pc: &Running) {
    let sync = ui.window.sync_row();
    sync.set_active(false);
    sync.set_active(true);
    settle(ui, sync, true);
    assert!(!pc.daemon.paused());
    sync.set_active(false);
    sync.set_active(true);
    sync.set_active(false);
    settle(ui, sync, false);
    assert!(pc.daemon.paused());
    sync.set_active(true);
    settle(ui, sync, true);
    assert!(!pc.daemon.paused());
}

/// The places of the choices "Send what I copy" and "Copies from this device".
const AUTO: u32 = 0;
const BY_HAND: u32 = 1;
const ASK: u32 = 1;
const NEVER: u32 = 2;

/// The page of the hostile device: what it shows, its grants, and "Remove".
fn device_page(ui: &Ui, daemons: &Daemons, pc: &Running, dir: &Path) {
    ui.open("<b>");
    let id = ui.window.open_device().unwrap();
    let peer = || {
        let peers = pc.daemon.core().peers();
        peers.into_iter().find(|p| p.id.to_string() == id).unwrap()
    };
    assert!(ui.texts().contains(&"Connected".to_owned()));
    ui.picture("device");
    ui.resize(360);
    ui.picture("device-360");
    // Both buttons are whole in a narrow window.
    let (send, _) = ui.window.file_rows().expect("file rows");
    let (browse, _) = ui.window.browse_rows().expect("rows");
    for button in [&send, &browse] {
        let bounds = button.compute_bounds(ui.window.widget()).expect("bounds");
        assert!(bounds.x() >= 0.0 && bounds.x() + bounds.width() <= 360.0);
    }
    ui.resize(480);
    // The details are closed at first, and have the full name.
    let fingerprint = peer().fingerprint;
    assert!(!ui.texts().contains(&fingerprint));
    ui.expand("Details");
    let texts = ui.texts();
    for want in ["Now", "Last seen", "Paired", fingerprint.as_str()] {
        assert!(texts.iter().any(|t| t == want), "{want}: {texts:?}");
    }
    // The header bar and the "Name" row.
    ui.assert_no_markup(2);
    let on = |grant| ui.switch(grant).is_active();
    let (send, receive) = ui.window.mode_rows().expect("device page");
    assert_eq!((send.selected(), receive.selected()), (AUTO, AUTO));
    // The choice is readable without opening the list, also one never changed.
    for row in [&send, &receive] {
        assert!(
            !row.subtitle().unwrap_or_default().is_empty(),
            "{}",
            row.title()
        );
    }
    assert!(!on(Grant::SendSensitive) && !on(Grant::ReceiveSensitive));
    ui.expand("Passwords");
    ui.resize_to(360, 1180);
    ui.picture("device-360-full");
    ui.resize(480);

    // Several quick changes, of two choices: the last one counts, and none jumps back.
    send.set_selected(NEVER);
    receive.set_selected(NEVER);
    send.set_selected(BY_HAND);
    assert!(ui.switch(Grant::SendSensitive).is_sensitive());
    assert!(!ui.switch(Grant::ReceiveSensitive).is_sensitive());
    for _ in 0..50 {
        assert_eq!((send.selected(), receive.selected()), (BY_HAND, NEVER));
        pump(Duration::from_millis(10));
    }
    wait("the daemon has them", || {
        let grants = peer().grants;
        grants.send.as_str() == "manual" && grants.recv.as_str() == "never" && !ui.window.busy()
    });
    receive.set_selected(ASK);
    ui.switch(Grant::SendSensitive).set_active(true);
    wait("the daemon has them", || {
        peer().grants.recv.as_str() == "ask" && peer().grants.send_sensitive && !ui.window.busy()
    });
    assert!(!peer().grants.recv_sensitive);
    ui.resize_to(360, 1180);
    ui.picture("device-modes-360-full");
    ui.resize(480);

    // Another program changes a grant.
    let change = GrantChanges {
        recv_sensitive: Some(true),
        ..GrantChanges::default()
    };
    {
        let _guard = daemons.runtime.enter();
        pc.daemon.set_peer_grants(&peer().id, change).unwrap();
    }
    wait("the switch follows", || on(Grant::ReceiveSensitive));

    // A refused change: back to what is true, and a word about it.
    deny(dir, Some("SetPeerGrants"));
    send.set_selected(NEVER);
    wait("the choice goes back", || {
        !ui.window.busy() && send.selected() == BY_HAND
    });
    pump(Duration::from_millis(300));
    assert!(ui.texts().contains(&"That did not work".to_owned()));
    assert_eq!(peer().grants.send.as_str(), "manual");
    ui.picture("grant-failed");
    deny(dir, Some("SetPaused"));
    ui.back();
    ui.window.sync_row().set_active(false);
    wait("the switch goes back", || {
        !ui.window.busy() && ui.window.sync_row().is_active()
    });
    assert!(!pc.daemon.paused());
    deny(dir, None);

    // Cancel is the default, and nothing happens before "Remove" is confirmed.
    let extra = daemons.start("extra", "Old laptop", false);
    daemons.pair(pc, &extra);
    wait("three devices", || ui.rows().len() == 3);
    ui.open("Old laptop");
    ui.remove();
    let dialog = ui.window.widget().visible_dialog().unwrap();
    let dialog = dialog.downcast::<adw::AlertDialog>().expect("alert dialog");
    assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
    assert_eq!(dialog.close_response(), "cancel");
    assert_eq!(dialog.heading().as_deref(), Some("Remove Old laptop?"));
    ui.picture("remove");
    ui.press("Cancel");
    wait("closed", || ui.window.widget().visible_dialog().is_none());
    pump(Duration::from_millis(300));
    assert_eq!(pc.daemon.core().peers().len(), 3);
    assert!(ui.window.open_device().is_some());
    ui.remove();
    ui.press("Remove");
    wait("removed", || {
        ui.rows().len() == 2
            && ui.window.open_device().is_none()
            && ui.window.widget().visible_dialog().is_none()
    });
    assert_eq!(pc.daemon.core().peers().len(), 2);
    assert!(!ui.window.banner().is_revealed(), "we removed it ourselves");
    daemons.stop(extra);

    // The question with a hostile name.
    ui.open("<b>");
    ui.remove();
    // Heading, header bar and name row.
    ui.assert_no_markup(1);
    ui.resize(360);
    ui.picture("remove-360");
    ui.resize(480);
    ui.press("Cancel");
    wait("closed", || ui.window.widget().visible_dialog().is_none());
    ui.back();
}

/// Pictures of what the daemons above cannot bring about.
fn samples(ui: &Ui) {
    let daemon = |status: &str, backend_state: &str| Snapshot {
        bus: Bus::Ready,
        running: true,
        properties: Properties {
            status: Some(status.into()),
            paused: false,
            backend_state: backend_state.into(),
            silent: String::new(),
        },
        detail: "cannot open the network connection: address in use".into(),
        unit: None,
    };
    ui.window.show_sample(Snapshot::default(), Vec::new());
    assert_eq!(ui.window.unavailable_picture(), Some(Picture::Waiting));
    ui.picture("connecting");
    ui.window
        .show_sample(daemon("failed", "running"), Vec::new());
    assert_eq!(ui.window.unavailable_picture(), Some(Picture::Attention));
    ui.picture("failed");

    let peer = |id: &str, name: &str, kind, state| Peer {
        id: id.into(),
        name: name.into(),
        kind,
        state,
        ..Peer::default()
    };
    let peers = vec![
        peer("a", &"W".repeat(64), Kind::Laptop, PeerState::Unconfirmed),
        peer(
            "b",
            "The old tablet in the kitchen drawer, second shelf",
            Kind::Tablet,
            PeerState::Offline,
        ),
        peer("c", "\u{200b}", Kind::Desktop, PeerState::Connected),
    ];
    ui.resize(360);
    ui.window
        .show_sample(daemon("running", "unavailable"), peers);
    assert_eq!(ui.status(), "Clipboard not available");
    ui.picture("long-names-360");
}

/// Hands out one fake clipboard after the other; a `None` is a refused access.
pub(super) struct Clipboards(pub(super) Mutex<Vec<Option<FakeBackend>>>);

impl Connector for Clipboards {
    fn connect(&self) -> BoxFuture<'_, Result<Connected, ConnectError>> {
        let next = self.0.lock().unwrap().pop().flatten();
        Box::pin(async move {
            match next {
                Some(fake) => Ok(Connected {
                    backend: Arc::new(fake),
                    name: "portal".into(),
                    degraded: false,
                }),
                None => Err(ConnectError {
                    backend: "portal".into(),
                    reason: "clipboard access was not allowed".into(),
                    retry: false,
                    denied: true,
                }),
            }
        })
    }
}

pub(super) fn no_access(scene: &Scene) {
    let Scene { ui, daemons, .. } = scene;
    let (first, second) = (FakeBackend::new(), FakeBackend::new());
    // Popped from the end: a clipboard, a refusal, a clipboard again.
    let clipboards = Clipboards(Mutex::new(vec![Some(second), None, Some(first.clone())]));
    let options = daemons.options("pc", "This PC", true, BackendChoice::Fake);
    let pc = daemons.start_daemon(options, Some(Arc::new(clipboards)));
    wait("running", || ui.window.view() == View::Running);
    wait("the clipboard", || {
        pc.daemon.glue_status().state == BackendState::Running
    });
    assert_eq!(ui.window.access(), None);
    assert_eq!(ui.window.picture(), Some(Picture::Waiting));

    first.simulate_end(ClipboardEvent::Stopped);
    wait("stopped", || {
        ui.window.access().as_deref() == Some("Clipboard sync was stopped")
    });
    assert_eq!(ui.window.picture(), Some(Picture::Attention));
    ui.picture("clipboard-stopped");
    ui.press("Allow again");
    wait("refused", || {
        ui.window.access().as_deref() == Some("Clipboard access was not allowed")
    });
    ui.picture("clipboard-denied");
    ui.press("Allow again");
    wait("allowed", || ui.window.access().is_none());
    assert_eq!(pc.daemon.glue_status().state, BackendState::Running);
    daemons.stop(pc);
}

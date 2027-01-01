// SPDX-License-Identifier: GPL-3.0-or-later
//! "Add device".

use nibble_daemon::daemon::{GrantChanges, SettingsChange};
use nibble_gtk::client::Update;
use nibble_gtk::pairing::Step;

use super::*;

// ----- pairing -----

/// Run a program against the test's compositor while the window serves its clipboard.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect(program);
    let mut status = None;
    wait(program, || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut out).unwrap();
    status.unwrap().success().then_some(out)
}

/// The clipboard of the test's compositor.
pub(super) fn pasted() -> Option<String> {
    run("wl-paste", &["--no-newline"])
}

/// `wl-copy`: its server stays in the background and holds the selection.
fn copy(text: &str) {
    let status = Command::new("wl-copy")
        .arg(text)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("wl-copy");
    assert!(status.success());
}

/// Keep the secret of a link for the search through the logs.
fn note(dir: &Path, link: &str) {
    let secret = link
        .split(['?', '&'])
        .find_map(|p| p.strip_prefix("s="))
        .expect("a link with a secret");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(SECRETS))
        .unwrap();
    std::io::Write::write_all(&mut file, format!("{secret}\n").as_bytes()).unwrap();
}

/// A link of `daemon`'s own window.
fn link_of(daemons: &Daemons, daemon: &Running, dir: &Path) -> String {
    let _guard = daemons.runtime.enter();
    let (link, _) = daemons
        .runtime
        .block_on(daemon.daemon.open_pairing_window(None, false))
        .expect("pairing window");
    note(dir, &link);
    link.to_string()
}

/// The `PairingUpdate`s on the bus, as `event reason`.
pub(super) fn watch_pairing() -> (gio::DBusConnection, Rc<std::cell::RefCell<Vec<String>>>) {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).unwrap();
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = seen.clone();
    #[allow(deprecated)]
    bus.signal_subscribe(
        None,
        Some(client::INTERFACE),
        Some("PairingUpdate"),
        Some(client::OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |_, _, _, _, _, args| {
            if let Some(u) = Update::from_variant(&args.child_value(0)) {
                let reason = u.reason.unwrap_or_default();
                sink.borrow_mut().push(format!("{} {reason}", u.event));
            }
        },
    );
    (bus, seen)
}

/// A clipboard counter of a daemon.
fn counter(daemon: &Running, name: &str) -> u64 {
    daemon.daemon.diagnostics().clipboard[name]
}

impl Ui {
    pub(super) fn add_device(&self) {
        WidgetExt::activate_action(self.window.widget(), "win.add-device", None).unwrap();
    }

    pub(super) fn step(&self) -> Step {
        self.window.pairing_step().expect("the dialog is open")
    }

    #[track_caller]
    pub(super) fn code(&self) {
        wait("our code", || {
            self.window.pairing_step() == Some(Step::Code)
        });
        pump(Duration::from_millis(300));
    }

    #[track_caller]
    fn failed(&self, message: &str) {
        wait(
            message,
            || matches!(self.window.pairing_step(), Some(Step::Failed { message: m, .. }) if m == message),
        );
    }

    pub(super) fn close_dialog(&self) {
        self.window.widget().visible_dialog().unwrap().close();
        wait("closed", || {
            self.window.widget().visible_dialog().is_none() && self.window.pairing_step().is_none()
        });
    }

    fn entry(&self) -> adw::EntryRow {
        self.widgets::<adw::EntryRow>().pop().expect("the entry")
    }

    /// Type a link and press "Pair".
    fn use_link(&self, link: &str) {
        self.entry().set_text(link);
        self.press("Pair");
    }

    pub(super) fn has_text(&self, text: &str) -> bool {
        self.texts().iter().any(|t| t == text)
    }

    /// Run `f` after a key press from a virtual keyboard. Like a user's click it gives the
    /// program the input serial without which Wayland lets nobody set the clipboard.
    pub(super) fn after_input(&self, f: impl FnOnce()) {
        // The keyboard is there as long as `wtype` runs.
        let mut keyboard = Killed(
            Command::new("wtype")
                .args(["-s", "200", "-k", "Shift_L", "-s", "20000"])
                .spawn()
                .expect("wtype"),
        );
        pump(Duration::from_millis(600));
        assert!(keyboard.0.try_wait().unwrap().is_none(), "wtype ran");
        f();
        pump(Duration::from_millis(300));
    }

    /// The three other ways: one list of rows with a tile and a chevron, below the code.
    fn ways(&self) {
        let rows: Vec<adw::ActionRow> = self
            .widgets::<adw::ActionRow>()
            .into_iter()
            .filter(|r| r.ancestor(adw::Dialog::static_type()).is_some())
            .collect();
        let titles: Vec<String> = rows.iter().map(|r| r.title().into()).collect();
        assert_eq!(
            titles,
            [
                "Show 8-digit code",
                "Enter code from another device",
                "Use a link"
            ]
        );
        assert!(rows.iter().all(|r| r.parent() == rows[0].parent()));
        assert!(rows.iter().all(|r| r.is_activatable()));
        let code = self.code_image().compute_bounds(self.window.widget());
        let first = rows[0].compute_bounds(self.window.widget());
        let (code, first) = (code.unwrap(), first.unwrap());
        assert!(first.y() >= code.y() + code.height());
    }

    fn dialog_scroll(&self) -> gtk::ScrolledWindow {
        let mut all = self.widgets::<gtk::ScrolledWindow>().into_iter();
        all.find(|s| s.ancestor(adw::Dialog::static_type()).is_some())
            .expect("the dialog scrolls")
    }

    /// At this size nothing is cut off at the sides, and scrolling reaches the last row.
    fn fits(&self, width: i32, height: i32) {
        self.resize_to(width, height);
        let scroll = self.dialog_scroll();
        let content = scroll.child().expect("content");
        let (min, ..) = content.measure(gtk::Orientation::Horizontal, -1);
        assert!(min <= scroll.width(), "{min} in {}", scroll.width());
        self.to_end();
        let last = self
            .widgets::<adw::ActionRow>()
            .into_iter()
            .find(|r| r.title() == "Use a link")
            .expect("the last row");
        let at = last.compute_bounds(self.window.widget()).unwrap();
        assert!(at.y() + at.height() <= height as f32, "{at:?}");
        assert!(
            at.x() >= 0.0 && at.x() + at.width() <= width as f32,
            "{at:?}"
        );
        let all = scroll.vadjustment();
        all.set_value(0.0);
        pump(Duration::from_millis(100));
    }

    fn to_end(&self) {
        let all = self.dialog_scroll().vadjustment();
        all.set_value(all.upper() - all.page_size());
        pump(Duration::from_millis(300));
    }

    /// The picture or icon of the result page.
    fn result_image(&self) -> gtk::Image {
        let images = self.widgets::<gtk::Image>().into_iter();
        let mut big = images
            .filter(|i| i.ancestor(adw::Dialog::static_type()).is_some() && i.pixel_size() >= 64);
        big.next().expect("the result")
    }

    /// "Copy link", and what is on the clipboard then.
    fn copy_link(&self, dir: &Path) -> String {
        self.after_input(|| {
            self.press(if self.has_text("Link copied") {
                "Link copied"
            } else {
                "Copy link"
            });
        });
        let link = pasted().expect("the link is on the clipboard");
        // Not `assert!` with the link in the message.
        assert!(link.starts_with("nibble://pair?"));
        note(dir, &link);
        link
    }

    fn code_image(&self) -> gtk::Image {
        let images = self.widgets::<gtk::Image>().into_iter();
        // Not the decoration of the main page behind the dialog.
        let mut codes = images.filter(|i| {
            i.paintable().is_some() && i.ancestor(adw::Dialog::static_type()).is_some()
        });
        codes.next().expect("the code")
    }

    /// The code on the screen is the link's, black on white, in every theme.
    fn check_code(&self, link: &str) {
        let code = qrcode::QrCode::with_error_correction_level(link, qrcode::EcLevel::L).unwrap();
        let modules = code.width() + 8;
        for scheme in [adw::ColorScheme::ForceLight, adw::ColorScheme::ForceDark] {
            adw::StyleManager::default().set_color_scheme(scheme);
            pump(Duration::from_millis(300));
            let picture = self.code_image();
            let bounds = picture.compute_bounds(self.window.widget()).unwrap();
            let edge = picture.paintable().expect("a code").intrinsic_width();
            let module = edge as usize / modules;
            assert!(module >= 4, "{module} pixels per module");
            assert_eq!(
                (bounds.width(), bounds.height()),
                (edge as f32, edge as f32),
                "not scaled"
            );
            let screen = self.render();
            let stride = screen.width() as usize * 4;
            let mut pixels = vec![0; stride * screen.height() as usize];
            screen.download(&mut pixels, stride);
            let (left, top) = (bounds.x().round() as usize, bounds.y().round() as usize);
            for y in 0..modules {
                for x in 0..modules {
                    let inside = (4..modules - 4).contains(&x) && (4..modules - 4).contains(&y);
                    let dark = inside && code[(x - 4, y - 4)] == qrcode::Color::Dark;
                    let at = (top + y * module + module / 2) * stride
                        + (left + x * module + module / 2) * 4;
                    let want = if dark { 0 } else { 255 };
                    assert_eq!(pixels[at..at + 3], [want; 3], "module {x},{y}");
                }
            }
        }
    }
}

/// A link whose device is gone.
fn dead_link(daemons: &Daemons, dir: &Path) -> String {
    let gone = daemons.start("gone", "Gone", false);
    let link = link_of(daemons, &gone, dir);
    daemons.stop(gone);
    link
}

/// How often the daemon's window was closed by a cancel.
pub(super) fn cancelled(seen: &std::cell::RefCell<Vec<String>>) -> usize {
    let seen = seen.borrow();
    seen.iter()
        .filter(|s| *s == "window-closed Cancelled")
        .count()
}

/// Our code, with a daemon that watches the real clipboard of the test's compositor.
pub(super) fn with_our_code(scene: &Scene) {
    let Scene {
        ui, daemons, dir, ..
    } = scene;
    let (_bus, seen) = watch_pairing();
    let closed = || cancelled(&seen);
    let pc = daemons.start_with("pc2", "This PC", true, BackendChoice::Auto);
    wait("running", || {
        ui.window.view() == View::Running && ui.status() == "No device connected"
    });
    assert!(ui.window.empty_state_visible());

    // Our code; another device uses it.
    let phone = daemons.start("phone2", "Anna's phone", false);
    ui.press("Add device");
    ui.code();
    ui.picture("pair-code");
    ui.ways();
    ui.fits(360, 360);
    ui.picture("pair-code-360x360");
    ui.to_end();
    ui.picture("pair-code-360x360-end");
    ui.fits(480, 640);
    ui.resize(360);
    ui.picture("pair-code-360");
    let link = ui.copy_link(dir);
    ui.check_code(&link);
    ui.resize(480);
    ui.picture("pair-copied");
    let types = run("wl-paste", &["--list-types"]).unwrap();
    assert!(types.contains("x-kde-passwordManagerHint"), "{types}");
    let hint = run(
        "wl-paste",
        &["--no-newline", "--type", "x-kde-passwordManagerHint"],
    );
    // The value should be "secret"; GTK cannot serve it (see `copy_link` in the dialog).
    assert!(matches!(hint.as_deref(), Some("" | "secret")), "{hint:?}");
    assert!(!ui.texts().iter().any(|t| t.contains("nibble:")));
    {
        let _guard = daemons.runtime.enter();
        phone.daemon.pair_from_link(&link).unwrap();
    }
    wait(
        "paired",
        || matches!(ui.window.pairing_step(), Some(Step::Paired(p)) if p.confirmed),
    );
    pump(Duration::from_millis(500));
    let its = pc.daemon.core().peers().remove(0).fingerprint_short;
    let own = phone.daemon.core().peers().remove(0).fingerprint_short;
    let keys = format!("Its key: {its}\nThis computer's key: {own}");
    assert!(ui.has_text(&keys), "{:?}", ui.texts());
    assert!(ui.has_text("Paired with Anna's phone"));
    // The linked tiles.
    assert!(ui.result_image().paintable().is_some());
    ui.picture("pair-success");
    assert!(
        !pasted().unwrap_or_default().starts_with("nibble:"),
        "the used link left the clipboard"
    );
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());

    // The daemon does not send a copied link on, whatever is allowed.
    wait("connected", || ui.status() == "Syncing with 1 device");
    let applied = || counter(&phone, "Applied");
    let sent = || pc.daemon.diagnostics().local_items;
    assert_eq!((applied(), sent()), (0, 0));
    ui.add_device();
    ui.code();
    let skipped = counter(&pc, "SkippedSensitive");
    ui.copy_link(dir);
    wait("the daemon saw it", || {
        counter(&pc, "SkippedSensitive") > skipped
    });
    pump(Duration::from_secs(1));
    assert_eq!((applied(), sent()), (0, 0), "a link was sent");
    copy("control one");
    wait("other text is sent", || applied() == 1);
    {
        let _guard = daemons.runtime.enter();
        let on = SettingsChange {
            sync_sensitive: Some(true),
            ..SettingsChange::default()
        };
        pc.daemon.set_settings(on).unwrap();
        let grants = GrantChanges {
            send_sensitive: Some(true),
            recv_sensitive: Some(true),
            ..GrantChanges::default()
        };
        for daemon in [&pc, &phone] {
            let peer = daemon.daemon.core().peers().remove(0).id;
            daemon.daemon.set_peer_grants(&peer, grants).unwrap();
        }
    }
    pump(Duration::from_secs(1));
    let rejected = counter(&pc, "RejectedByCore");
    ui.copy_link(dir);
    wait("the daemon read it and refused", || {
        counter(&pc, "RejectedByCore") > rejected
    });
    pump(Duration::from_secs(1));
    assert_eq!((applied(), sent()), (1, 1), "a link was sent");
    copy("control two");
    wait("other text is still sent", || applied() == 2);

    // Closing the dialog closes the daemon's window.
    let link = ui.copy_link(dir);
    let before = closed();
    ui.close_dialog();
    wait("the window is closed", || closed() == before + 1);
    assert_ne!(pasted().unwrap_or_default(), link);

    // Another program's attempt does not move our dialog.
    let dead = dead_link(daemons, dir);
    ui.add_device();
    ui.code();
    {
        let _guard = daemons.runtime.enter();
        pc.daemon.pair_from_link(&dead).unwrap();
    }
    pump(Duration::from_secs(1));
    assert_eq!(ui.step(), Step::Code);
    pc.daemon.core().cancel_pairing();
    ui.failed("The code is closed.");
    ui.picture("pair-closed");

    // A new code; then another program opens a window of its own.
    ui.press("New code");
    ui.code();
    link_of(daemons, &pc, dir);
    ui.failed("The code is closed.");
    pc.daemon.core().cancel_pairing();
    ui.press("New code");
    ui.code();
    daemons.stop(pc);
    daemons.stop(phone);
}

/// "Use a link", and the ways a dialog ends.
pub(super) fn with_a_link(scene: &Scene) {
    let Scene {
        ui,
        daemons,
        app,
        dir,
    } = scene;
    let (_bus, seen) = watch_pairing();
    let closed = || cancelled(&seen);
    let pc = daemons.start("pc2", "This PC", true);
    wait("running", || ui.window.view() == View::Running);
    let dead = dead_link(daemons, dir);
    ui.add_device();
    ui.code();

    // "Use a link": our window closes first.
    let before = closed();
    ui.press("Use a link");
    wait("our window is closed", || closed() == before + 1);
    ui.picture("pair-link");
    assert_eq!(ui.step(), Step::Entry { error: None });
    let refused = |link: &str, words: &str| {
        ui.use_link(link);
        wait(words, || ui.has_text(words));
        assert_eq!(ui.entry().text(), "", "the entry keeps nothing");
    };
    refused("hello", "This is not a valid pairing link. Copy it again.");
    let own_link = link_of(daemons, &pc, dir);
    refused(
        &own_link,
        "This is this computer's own link. Use it on the other device.",
    );
    pc.daemon.core().cancel_pairing();
    {
        let _guard = daemons.runtime.enter();
        pc.daemon.pair_from_link(&dead).unwrap();
    }
    refused(
        &dead,
        "Another pairing attempt is still running. Try again in a moment.",
    );
    ui.picture("pair-busy");
    pc.daemon.core().cancel_pairing();
    pump(Duration::from_millis(500));

    // A link nobody answers.
    ui.use_link(&dead);
    wait("connecting", || {
        matches!(ui.window.pairing_step(), Some(Step::Connecting { .. }))
    });
    ui.picture("pair-connecting");
    wait("it fails", || {
        matches!(ui.window.pairing_step(), Some(Step::Failed { .. }))
    });
    pump(Duration::from_millis(300));
    assert_eq!(
        ui.result_image().icon_name().as_deref(),
        Some("dialog-warning-symbolic")
    );
    ui.picture("pair-failed");
    ui.press("Try again");

    // A pasted link that works, with blanks around it.
    let laptop = daemons.start("laptop2", HOSTILE, false);
    let link = link_of(daemons, &laptop, dir);
    ui.use_link(&format!("  {link} \t"));
    wait(
        "paired",
        || matches!(ui.window.pairing_step(), Some(Step::Paired(p)) if p.confirmed),
    );
    pump(Duration::from_millis(500));
    ui.assert_no_markup(1);
    ui.picture("pair-success-link");
    ui.press("Done");
    wait("closed", || ui.window.pairing_step().is_none());

    // Stored here, not yet confirmed there: not a success.
    ui.add_device();
    ui.code();
    ui.window.inject_update(&Update {
        event: "paired".into(),
        peer_id: Some("nobody".into()),
        peer_name: Some("Old laptop".into()),
        peer_fingerprint: Some("AAAA-BBBB".into()),
        own_fingerprint: Some("CCCC-DDDD".into()),
        peer_confirmed: Some(false),
        ..Update::default()
    });
    pump(Duration::from_millis(300));
    assert!(ui.has_text("Waiting for Old laptop"), "{:?}", ui.texts());
    assert!(
        !ui.texts()
            .iter()
            .any(|t| t.starts_with("Paired") || t == "Done")
    );
    assert!(ui.result_image().paintable().is_none(), "not yet linked");
    ui.resize(360);
    ui.picture("pair-unconfirmed-360");
    ui.resize(480);
    ui.close_dialog();
    pc.daemon.core().cancel_pairing();
    pump(Duration::from_millis(300));

    // Closing the program's window closes the daemon's too.
    let second = Window::new(app);
    wait("running", || second.view() == View::Running);
    second.widget().present();
    WidgetExt::activate_action(second.widget(), "win.add-device", None).unwrap();
    wait("its code", || second.pairing_step() == Some(Step::Code));
    let before = closed();
    second.widget().close();
    wait("the window is closed", || closed() == before + 1);
    second.widget().destroy();

    // The daemon goes while the dialog is open.
    ui.add_device();
    ui.code();
    daemons.stop(pc);
    wait("gone", || {
        ui.window.view() == View::NotRunning
            && ui.window.pairing_step().is_none()
            && ui.window.widget().visible_dialog().is_none()
    });
    daemons.stop(laptop);
}

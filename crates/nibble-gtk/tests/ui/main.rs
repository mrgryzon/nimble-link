// SPDX-License-Identifier: GPL-3.0-or-later
//! The window against real daemons: a private session bus, a headless sway, fake clipboards
//! and throwaway directories. It drives the real widgets and writes pictures of every state to
//! `target/ui/`. Skips when `dbus-daemon` or `sway` is missing.
//!
//! Each test starts the program again, with its own bus, compositor, directories and a clean
//! environment: GTK reads its environment once and wants one thread, and nothing of the user's
//! session may be reachable. So the tests run side by side, under `cargo test` and nextest.
#![allow(clippy::print_stderr)]

mod browse;
mod code;
mod devices;
mod files;
mod pairing;
mod settings;
mod waiting;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use nibble_daemon::daemon::{self, Options, Running};
use nibble_daemon::glue::Connector;
use nibble_daemon::settings::BackendChoice;
use nibble_gtk::client::{self, Grant};
use nibble_gtk::state::View;
use nibble_gtk::window::Window;

/// The pairing secrets the test saw, for the outer process to search the logs for.
const SECRETS: &str = "secrets";
const CHILD: &str = "NIBBLE_UI_CHILD";
const WAIT: Duration = Duration::from_secs(20);
/// 64 bytes at most reach the peer: markup, a bidi override and newlines.
const HOSTILE: &str = "<b>x</b>\u{202e}gnp.exe\n\n<span size='99999'>&amp;\nlong long long";

// `links`: how many pairing links the test makes, at least.

#[test]
fn main_page_and_device_page() {
    scenario("main_page_and_device_page", 0, devices::main_and_device);
}

#[test]
fn clipboard_access_stopped_or_refused() {
    scenario("clipboard_access_stopped_or_refused", 0, devices::no_access);
}

#[test]
fn following_the_daemon() {
    scenario("following_the_daemon", 0, devices::following);
}

#[test]
fn sending_files() {
    scenario("sending_files", 0, files::sending);
}

#[test]
fn browsing_shared_folders() {
    scenario("browsing_shared_folders", 0, browse::browsing);
}

#[test]
fn where_to_sync() {
    scenario("where_to_sync", 0, settings::where_to_sync);
}

#[test]
fn pairing_with_our_code() {
    scenario("pairing_with_our_code", 3, pairing::with_our_code);
}

#[test]
fn pairing_with_a_link() {
    scenario("pairing_with_a_link", 3, pairing::with_a_link);
}

#[test]
fn pairing_shows_an_8_digit_code() {
    scenario("pairing_shows_an_8_digit_code", 0, code::show);
}

#[test]
fn pairing_enters_an_8_digit_code() {
    scenario("pairing_enters_an_8_digit_code", 0, code::enter);
}

#[test]
fn settings_page() {
    scenario("settings_page", 0, settings::settings);
}

#[test]
fn unit_state() {
    scenario("unit_state", 0, settings::unit_state);
}

#[test]
fn diagnostics_page() {
    scenario("diagnostics_page", 0, settings::diagnostics);
}

#[test]
fn copies_that_wait() {
    scenario("copies_that_wait", 0, waiting::waiting);
}

/// Run with `-- --ignored pictures_for_the_readme`, then see docs/screenshots/README.md.
#[test]
#[ignore = "only makes pictures"]
fn pictures_for_the_readme() {
    scenario("pictures_for_the_readme", 0, waiting::for_the_readme);
}

#[test]
fn second_start() {
    if let Some(session) = Session::start() {
        single_instance(&session.address, || {
            session.clean(Path::new(env!("CARGO_BIN_EXE_nibble-gtk")))
        });
    }
}

/// What the tray does: the bus starts the program as a service, `Activate` opens its window, and
/// closing the window ends it.
#[test]
fn activation_over_the_bus() {
    let Some(session) = Session::start() else {
        return;
    };
    let dir = session.tmp.path();
    let program = env!("CARGO_BIN_EXE_nibble-gtk");
    // The bus gives an activated program its own environment, which is empty here.
    let environment: String = session
        .clean(Path::new(program))
        .get_envs()
        .filter_map(|(k, v)| Some(format!(" {}={}", k.to_str()?, v?.to_str()?)))
        .filter(|e| !e.starts_with(" PATH=") && !e.starts_with(" G_MESSAGES_DEBUG="))
        .collect();
    std::fs::write(
        dir.join("services/window.service"),
        format!(
            "[D-BUS Service]\nName={}\nExec=/usr/bin/env{environment} {program} --gapplication-service\n",
            nibble_gtk::APP_ID
        ),
    )
    .unwrap();
    let bus = gio::DBusConnection::for_address_sync(
        &session.address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap();
    let call =
        |name: &str, path: &str, interface: &str, method: &str, args: Option<glib::Variant>| {
            bus.call_sync(
                Some(name),
                path,
                interface,
                method,
                args.as_ref(),
                None,
                gio::DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
            )
            .unwrap()
        };
    let daemon = |method: &str, args: Option<glib::Variant>| {
        call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            args,
        )
    };
    daemon("ReloadConfig", None);
    let platform_data = std::collections::HashMap::<String, glib::Variant>::new();
    call(
        nibble_gtk::APP_ID,
        "/io/github/mrgryzon/Nibble",
        "org.freedesktop.Application",
        "Activate",
        Some((platform_data,).to_variant()),
    );

    let ipc = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("sway-ipc.")
        })
        .expect("sway's socket");
    let sway = |args: &[&str]| {
        let out = Command::new("swaymsg")
            .arg("-s")
            .arg(&ipc)
            .args(args)
            .output()
            .expect("swaymsg");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let shown = || sway(&["-t", "get_tree"]).contains(nibble_gtk::APP_ID);
    let owned = || {
        daemon("NameHasOwner", Some((nibble_gtk::APP_ID,).to_variant()))
            .get::<(bool,)>()
            .unwrap()
            .0
    };
    let poll = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    poll("the window opens", &shown);
    sway(&[&format!("[app_id=\"{}\"] kill", nibble_gtk::APP_ID)]);
    poll("the program ends with its window", &|| !owned());
}

/// Run `run` in a process of its own.
fn scenario(name: &str, links: usize, run: fn(&Scene)) {
    match std::env::var_os(CHILD) {
        Some(dir) => {
            let scene = Scene::new(Path::new(&dir));
            run(&scene);
            scene.ui.window.widget().close();
        }
        None => outer(name, links),
    }
}

// ----- the outer process: bus, compositor, environment -----

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn have(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

/// A bus that activates only what the test puts into `services/`.
fn start_bus(dir: &Path) -> (Killed, String) {
    let services = dir.join("services");
    std::fs::create_dir_all(&services).unwrap();
    let config = dir.join("bus.conf");
    std::fs::write(
        &config,
        format!(
            r#"<busconfig><type>session</type><listen>unix:tmpdir={}</listen>
<servicedir>{}</servicedir><policy context="default"><allow send_destination="*" eavesdrop="true"/>
<allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
            dir.display(),
            services.display()
        ),
    )
    .unwrap();
    let mut bus = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address=1"])
        .env_clear()
        .stdout(Stdio::piped())
        .spawn()
        .expect("dbus-daemon");
    let mut address = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(bus.stdout.take().unwrap()),
        &mut address,
    )
    .unwrap();
    (Killed(bus), address.trim().to_owned())
}

/// A headless sway whose windows float, so that they keep the size they ask for.
fn start_sway(dir: &Path) -> Option<(Killed, PathBuf)> {
    let config = dir.join("sway.conf");
    std::fs::write(
        &config,
        "output * resolution 1280x1200\nfor_window [app_id=\".*\"] floating enable, border none\n",
    )
    .unwrap();
    let mut sway = Killed(
        Command::new("sway")
            .arg("-c")
            .arg(&config)
            .env_clear()
            .env("PATH", std::env::var_os("PATH")?)
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?,
    );
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline && sway.0.try_wait().ok()?.is_none() {
        let socket = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("wayland-") && !name.ends_with(".lock")
            });
        if let Some(s) = socket
            && std::os::unix::net::UnixStream::connect(&s).is_ok()
        {
            return Some((sway, s));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// A private bus, a compositor and a directory.
struct Session {
    _bus: Killed,
    _sway: Killed,
    address: String,
    socket: PathBuf,
    pictures: PathBuf,
    /// Removed last.
    tmp: tempfile::TempDir,
}

impl Session {
    fn start() -> Option<Self> {
        for bin in ["dbus-daemon", "sway", "wl-copy", "wl-paste", "wtype"] {
            if !have(bin) {
                eprintln!("SKIP: {bin} not installed");
                return None;
            }
        }
        let tmp = tempfile::Builder::new()
            .prefix("nibble-ui-")
            .tempdir()
            .unwrap();
        let dir = tmp.path().to_owned();
        let dir = dir.as_path();
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let (bus, address) = start_bus(dir);
        let Some((sway, socket)) = start_sway(dir) else {
            eprintln!("SKIP: sway did not start");
            return None;
        };
        let pictures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui");
        std::fs::create_dir_all(&pictures).unwrap();

        Some(Self {
            _bus: bus,
            _sway: sway,
            address,
            socket,
            pictures,
            tmp,
        })
    }

    fn clean(&self, program: &Path) -> Command {
        let dir = self.tmp.path();
        let mut c = Command::new(program);
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CONFIG_DIRS", dir.join("xdg"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("LANG", "C.UTF-8")
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("WAYLAND_DISPLAY", &self.socket)
            .env("GDK_BACKEND", "wayland")
            .env("GSK_RENDERER", "cairo")
            .env("GSETTINGS_BACKEND", "memory")
            .env("GTK_A11Y", "none")
            // Everything GLib and GTK would say, for the search for the link below.
            .env("G_MESSAGES_DEBUG", "all")
            .env("NIBBLE_UI_PICTURES", &self.pictures);
        c
    }
}

fn outer(name: &str, links: usize) {
    let Some(session) = Session::start() else {
        return;
    };
    let dir = session.tmp.path();
    let out = session
        .clean(&std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--include-ignored"])
        .env(CHILD, dir)
        .output()
        .unwrap();
    // Every log line of the window and the daemons (at trace level) is in here.
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    let secrets = std::fs::read_to_string(dir.join(SECRETS)).unwrap_or_default();
    let leaks =
        |line: &str| line.contains("nibble://pair?") || secrets.lines().any(|s| line.contains(s));
    if !out.status.success() {
        // The panic and what it says, never a line with a link.
        let from = said.lines().skip_while(|l| !l.contains("panicked"));
        for line in from.filter(|l| !leaks(l)).take(6) {
            eprintln!("{line}");
        }
        panic!("the window test failed: {}", out.status);
    }
    assert!(said.lines().count() > 100, "the logs were not captured");
    assert!(secrets.lines().count() >= links, "links were noted");
    assert_eq!(
        said.lines().filter(|l| leaks(l)).count(),
        0,
        "a pairing link or its secret was logged"
    );
    // A name from a device reached a widget that reads markup.
    assert!(!said.contains("from markup"), "markup was parsed");
}

/// A second start of the program ends at once and leaves the first one running.
fn single_instance(address: &str, program: impl Fn() -> Command) {
    let bus = gio::DBusConnection::for_address_sync(
        address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap();
    let owned = || {
        bus.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            Some(&(nibble_gtk::APP_ID,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .unwrap()
        .get::<(bool,)>()
        .unwrap()
        .0
    };
    let poll = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    poll("the test's window is gone", Box::new(|| !owned()));
    let mut first = Killed(program().spawn().unwrap());
    poll("the first instance takes the name", Box::new(owned));
    let mut second = Killed(program().spawn().unwrap());
    let mut exit = None;
    poll(
        "the second instance ends",
        Box::new(|| {
            exit = second.0.try_wait().unwrap();
            exit.is_some()
        }),
    );
    assert!(exit.unwrap().success());
    assert!(first.0.try_wait().unwrap().is_none(), "the first one stays");
}

// ----- the inner process: the window -----

struct Ui {
    window: Rc<Window>,
    pictures: PathBuf,
}

/// Run the main loop for `time`.
fn pump(time: Duration) {
    let context = glib::MainContext::default();
    let end = Instant::now() + time;
    while Instant::now() < end {
        while context.iteration(false) {}
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[track_caller]
fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        pump(Duration::from_millis(10));
    }
}

impl Ui {
    fn rows(&self) -> Vec<(String, String)> {
        self.window
            .peer_rows()
            .iter()
            .map(|r| (r.title().into(), r.subtitle().unwrap_or_default().into()))
            .collect()
    }

    fn status(&self) -> String {
        self.window.sync_row().subtitle().unwrap_or_default().into()
    }

    fn picture(&self, name: &str) {
        for (scheme, suffix) in [
            (adw::ColorScheme::ForceLight, "light"),
            (adw::ColorScheme::ForceDark, "dark"),
        ] {
            adw::StyleManager::default().set_color_scheme(scheme);
            pump(Duration::from_millis(250));
            self.render()
                .save_to_png(self.pictures.join(format!("{name}-{suffix}.png")))
                .unwrap();
        }
    }

    /// The colour of the window's pixel at the left middle of `widget`, inside its edge.
    fn pixel(&self, widget: &impl IsA<gtk::Widget>) -> [u8; 3] {
        let bounds = widget.compute_bounds(self.window.widget()).expect("bounds");
        let x = bounds.x() as usize + 12;
        let y = (bounds.y() + bounds.height() / 2.0) as usize;
        let texture = self.render();
        let stride = 4 * texture.width() as usize;
        let mut data = vec![0; stride * texture.height() as usize];
        texture.download(&mut data, stride);
        // Premultiplied BGRA, and the window is opaque here.
        let at = y * stride + 4 * x;
        [data[at + 2], data[at + 1], data[at]]
    }

    /// The window as it is drawn now.
    fn render(&self) -> gdk::Texture {
        let window = self.window.widget();
        let (width, height) = (window.width(), window.height());
        let paintable = gtk::WidgetPaintable::new(Some(window));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, f64::from(width), f64::from(height));
        let node = snapshot.to_node().expect("something was drawn");
        let all = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
        window
            .renderer()
            .expect("renderer")
            .render_texture(node, Some(&all))
    }

    fn resize(&self, width: i32) {
        self.resize_to(width, 640);
    }

    fn resize_to(&self, width: i32, height: i32) {
        self.window.widget().set_default_size(width, height);
        wait("the window has the size", || {
            let w = self.window.widget();
            w.width() == width && w.height() == height
        });
        // Dialogs lay out again.
        pump(Duration::from_millis(300));
    }

    fn widgets<T: IsA<gtk::Widget>>(&self) -> Vec<T> {
        fn walk<T: IsA<gtk::Widget>>(widget: &gtk::Widget, found: &mut Vec<T>) {
            if !widget.is_child_visible() || !widget.is_visible() {
                return;
            }
            if let Some(w) = widget.downcast_ref::<T>() {
                found.push(w.clone());
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                walk(&c, found);
                child = c.next_sibling();
            }
        }
        let mut found = Vec::new();
        walk(self.window.widget().upcast_ref(), &mut found);
        found
    }

    fn texts(&self) -> Vec<String> {
        self.widgets::<gtk::Label>()
            .iter()
            .map(|l| l.label().into())
            .collect()
    }

    /// The hostile name is on screen only as plain text.
    fn assert_no_markup(&self, at_least: usize) {
        let hostile: Vec<gtk::Label> = self
            .widgets::<gtk::Label>()
            .into_iter()
            .filter(|l| l.label().contains("<b>x</b>"))
            .collect();
        assert!(hostile.len() >= at_least, "{}", hostile.len());
        for label in hostile {
            assert!(!label.uses_markup(), "{}", label.label());
        }
    }

    /// Press the button with this text, or activate the row that has it as its title.
    fn press(&self, text: &str) {
        // A button's text is its label property or a label inside it.
        let labels: Vec<gtk::Label> = self
            .widgets::<gtk::Label>()
            .into_iter()
            .filter(|l| l.label() == text)
            .collect();
        let button = labels
            .iter()
            .find_map(|l| l.ancestor(gtk::Button::static_type()))
            .and_downcast::<gtk::Button>();
        if let Some(button) = button {
            button.emit_clicked();
            return;
        }
        let row = labels
            .iter()
            .find_map(|l| l.ancestor(adw::ActionRow::static_type()))
            .and_downcast::<adw::ActionRow>()
            .filter(|r| r.is_activatable())
            .unwrap_or_else(|| panic!("button {text}: {:?}", self.texts()));
        assert!(WidgetExt::activate(&row));
    }

    fn row(&self, name: &str) -> adw::ActionRow {
        let rows = self.window.peer_rows();
        let row = rows.iter().find(|r| r.title().starts_with(name));
        row.expect("row").clone()
    }

    /// The text of "Send files" or "Browse files".
    fn label_of(button: &gtk::Button) -> String {
        let content = button.child().and_downcast::<adw::ButtonContent>();
        content.expect("an icon and a label").label().into()
    }

    /// Open the expander with this title.
    fn expand(&self, title: &str) {
        let rows = self.widgets::<adw::ExpanderRow>();
        let row = rows.iter().find(|r| r.title() == title).expect("expander");
        row.set_expanded(true);
        pump(Duration::from_millis(500));
    }

    /// Activate a device's row, as a click or Enter does.
    fn open(&self, name: &str) {
        assert!(WidgetExt::activate(&self.row(name)));
        wait("the device page", || self.window.open_device().is_some());
        pump(Duration::from_millis(300));
    }

    fn back(&self) {
        WidgetExt::activate_action(self.window.widget(), "navigation.pop", None)
            .or_else(|_| {
                let header = self.widgets::<adw::HeaderBar>();
                let last = header.last().expect("header bar");
                WidgetExt::activate_action(last, "navigation.pop", None)
            })
            .unwrap();
        wait("back", || self.window.open_device().is_none());
        pump(Duration::from_millis(300));
    }

    fn switch(&self, grant: Grant) -> adw::SwitchRow {
        self.window.grant_row(grant).expect("device page")
    }

    fn remove(&self) {
        assert!(WidgetExt::activate(&self.window.remove_row().unwrap()));
        wait("the question", || {
            self.window.widget().visible_dialog().is_some()
        });
        pump(Duration::from_millis(300));
    }
}

struct Daemons {
    runtime: tokio::runtime::Runtime,
    dir: PathBuf,
}

impl Daemons {
    /// A daemon in `dir/<id>`; only the one with `dbus` is on the bus.
    fn start(&self, id: &str, name: &str, dbus: bool) -> Running {
        self.start_with(id, name, dbus, BackendChoice::Fake)
    }

    fn start_with(&self, id: &str, name: &str, dbus: bool, backend: BackendChoice) -> Running {
        let options = self.options(id, name, dbus, backend);
        self.start_daemon(options, None)
    }

    fn options(&self, id: &str, name: &str, dbus: bool, backend: BackendChoice) -> Options {
        Options {
            data_dir: Some(self.dir.join(id)),
            backend: Some(backend),
            no_dbus: !dbus,
            session_bus_address: std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
            no_notify: true,
            name: Some(name.into()),
            bind: Some([127, 0, 0, 1].into()),
            port: Some(0),
            no_mdns: true,
            loopback_dev: true,
            dev_fast_dial: true,
            ..Options::default()
        }
    }

    fn start_daemon(&self, options: Options, connector: Option<Arc<dyn Connector>>) -> Running {
        self.runtime
            .block_on(daemon::start(options, connector))
            .expect("daemon starts")
    }

    fn stop(&self, daemon: Running) {
        self.runtime.block_on(daemon.shutdown());
    }

    /// `other` pairs with the window's daemon.
    fn pair(&self, pc: &Running, other: &Running) {
        let _guard = self.runtime.enter();
        let (link, _) = self
            .runtime
            .block_on(pc.daemon.open_pairing_window(None, false))
            .expect("pairing window");
        other.daemon.pair_from_link(&link).expect("pairing starts");
        let id = other.daemon.core().identity().device_id;
        wait("paired", || {
            pc.daemon.core().peer(&id).is_some()
                && other
                    .daemon
                    .core()
                    .peer(&pc.daemon.core().identity().device_id)
                    .is_some()
        });
    }
}

/// `SetPaused` from another program.
fn set_paused_elsewhere(paused: bool) {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).unwrap();
    let done = Rc::new(std::cell::Cell::new(false));
    let flag = done.clone();
    bus.call(
        Some(client::BUS_NAME),
        client::OBJECT_PATH,
        client::INTERFACE,
        "SetPaused",
        Some(&(paused,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        -1,
        gio::Cancellable::NONE,
        move |result| {
            result.expect("SetPaused");
            flag.set(true);
        },
    );
    wait("SetPaused answered", || done.get());
}

/// The window of a test, before any daemon.
struct Scene {
    ui: Ui,
    daemons: Daemons,
    app: adw::Application,
    dir: PathBuf,
}

impl Scene {
    fn new(dir: &Path) -> Self {
        tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
            .with_writer(std::io::stderr)
            .init();
        adw::init().expect("GTK on the headless compositor");
        gtk::Settings::default()
            .unwrap()
            .set_gtk_enable_animations(false);
        let app = nibble_gtk::app();
        app.register(gio::Cancellable::NONE).unwrap();

        // Something to activate, which only leaves a mark: the window must not use it unasked.
        let mark = dir.join("activated");
        std::fs::write(
            dir.join("services/nibbled.service"),
            format!(
                "[D-BUS Service]\nName={}\nExec=/bin/sh -c 'touch {}; exit 1'\n",
                client::BUS_NAME,
                mark.display()
            ),
        )
        .unwrap();

        let ui = Ui {
            window: Window::new(&app),
            pictures: std::env::var_os("NIBBLE_UI_PICTURES").unwrap().into(),
        };
        ui.window.widget().present();
        let daemons = Daemons {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            dir: dir.join("state"),
        };

        Self {
            ui,
            daemons,
            app,
            dir: dir.to_owned(),
        }
    }
}

/// Flip a switch back and forth without waiting: the last wish counts, and the switch never
/// jumps back to an older state.
#[track_caller]
fn settle(ui: &Ui, switch: &adw::SwitchRow, on: bool) {
    for _ in 0..50 {
        assert_eq!(switch.is_active(), on, "the switch jumped");
        pump(Duration::from_millis(10));
    }
    wait("the calls are done", || !ui.window.busy());
    pump(Duration::from_millis(200));
    assert_eq!(switch.is_active(), on);
}

/// Make the bus refuse one method of the daemon (or none).
fn deny(dir: &Path, method: Option<&str>) {
    let config = dir.join("bus.conf");
    let text = std::fs::read_to_string(&config).unwrap();
    let base = text.split("<!--deny-->").next().unwrap().to_owned();
    let base = base.strip_suffix("</policy></busconfig>").unwrap_or(&base);
    let rule = method.map_or_else(String::new, |m| {
        format!(
            "<deny send_interface=\"{}\" send_member=\"{m}\"/>",
            client::INTERFACE
        )
    });
    std::fs::write(
        &config,
        format!("{base}<!--deny-->{rule}</policy></busconfig>"),
    )
    .unwrap();
    gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .unwrap()
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ReloadConfig",
            None,
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
        )
        .unwrap();
}

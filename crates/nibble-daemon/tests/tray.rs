// SPDX-License-Identifier: GPL-3.0-or-later
//! The tray against a fake `org.kde.StatusNotifierWatcher` on a private session bus. `nibbled`
//! runs as a child process because ksni connects to the session bus named by the environment
//! (and setting it in-process would need `unsafe`).
#![cfg(feature = "tray")]
#![allow(clippy::print_stderr)]

mod common;

use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Bus, WAIT};
use nibble_daemon::dbus::{BUS_NAME, INTERFACE, OBJECT_PATH};
use nibble_daemon::dto::SettingsDto;
use zbus::{Connection, Proxy, interface};
use zbus::{OwnedVariant, Variant};

/// A watcher that records what registers.
struct Watcher {
    items: Arc<Mutex<Vec<String>>>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, service: &str) {
        self.items.lock().unwrap().push(service.to_owned());
    }
    fn register_status_notifier_host(&self, _service: &str) {}
    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }
    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

struct Daemon {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start(bus: &Bus, extra: &[&str]) -> Self {
        Self::start_with_path(bus, extra, None)
    }

    fn start_with_path(bus: &Bus, extra: &[&str], path: Option<&std::path::Path>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nibbled"));
        if let Some(path) = path {
            command.env("PATH", path);
        }
        let child = command
            .args(["--data-dir"])
            .arg(dir.path())
            .args([
                "--backend",
                "fake",
                "--no-mdns",
                "--no-iface-filter",
                "--no-notify",
                "--loopback-dev",
                "--bind",
                "127.0.0.1",
                "--port",
                "0",
                "--session-bus-address",
                &bus.address,
            ])
            .args(extra)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self { child, _dir: dir }
    }

    /// Kill it and return its log.
    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut s = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut s);
        }
        s
    }
}

async fn client(bus: &Bus) -> Connection {
    zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .unwrap()
}

async fn api(c: &Connection) -> Proxy<'static> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Ok(p) = Proxy::new_owned(c.clone(), BUS_NAME, OBJECT_PATH, INTERFACE).await
            && p.call::<_, _, SettingsDto>("GetSettings", &())
                .await
                .is_ok()
        {
            return p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon API did not appear"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type Props = HashMap<String, OwnedVariant>;

/// The root's children as `(id, properties)`.
async fn layout(c: &Connection, service: &str) -> Vec<(i32, Props)> {
    let p = Proxy::new(c, service, "/MenuBar", "com.canonical.dbusmenu")
        .await
        .unwrap();
    let (_rev, (_id, _props, kids)): (u32, (i32, Props, Vec<OwnedVariant>)) = p
        .call("GetLayout", &(0i32, 1i32, Vec::<&str>::new()))
        .await
        .unwrap();
    kids.iter()
        .map(|k| {
            let Variant::Structure(s) = &**k else {
                panic!("child is not a struct: {k:?}")
            };
            let f = s.fields();
            let id = i32::try_from(&f[0]).unwrap();
            let Variant::Dict(d) = &f[1] else {
                panic!("no dict")
            };
            let props: Props = d.try_clone().unwrap().try_into().unwrap();
            (id, props)
        })
        .collect()
}

fn label(p: &Props) -> String {
    p.get("label")
        .and_then(|v| <&str>::try_from(v).ok())
        .unwrap_or("")
        .to_owned()
}

fn labels(l: &[(i32, Props)]) -> Vec<String> {
    l.iter()
        .map(|(_, p)| label(p))
        .filter(|s| !s.is_empty())
        .collect()
}

async fn wait_layout(
    c: &Connection,
    service: &str,
    mut ok: impl FnMut(&[(i32, Props)]) -> bool,
) -> Vec<(i32, Props)> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let l = layout(c, service).await;
        if ok(&l) {
            return l;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "layout did not match: {:?}",
            labels(&l)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn click(c: &Connection, service: &str, id: i32) {
    let p = Proxy::new(c, service, "/MenuBar", "com.canonical.dbusmenu")
        .await
        .unwrap();
    p.call::<_, _, ()>("Event", &(id, "clicked", Variant::I32(0), 0u32))
        .await
        .unwrap();
}

fn find(l: &[(i32, Props)], text: &str) -> (i32, Props) {
    l.iter()
        .find(|(_, p)| label(p).starts_with(text))
        .unwrap_or_else(|| panic!("no item {text:?} in {:?}", labels(l)))
        .clone()
}

fn toggled(p: &Props) -> bool {
    p.get("toggle-state")
        .and_then(|v| i32::try_from(v).ok())
        .is_some_and(|n| n == 1)
}

async fn name_has_owner(c: &Connection, name: &str) -> bool {
    zbus::fdo::DBusProxy::new(c)
        .await
        .unwrap()
        .name_has_owner(name.try_into().unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn item_registers_exposes_the_menu_and_pause_toggles_the_daemon() {
    let Some(bus) = Bus::start() else { return };
    let items = Arc::new(Mutex::new(Vec::new()));
    let c = client(&bus).await;
    c.object_server()
        .at(
            "/StatusNotifierWatcher",
            Watcher {
                items: items.clone(),
            },
        )
        .await
        .unwrap();
    c.request_name("org.kde.StatusNotifierWatcher")
        .await
        .unwrap();

    let d = Daemon::start(&bus, &[]);
    let proxy = api(&c).await;
    assert!(
        common::until(WAIT, || !items.lock().unwrap().is_empty()).await,
        "item registers"
    );
    let service = items.lock().unwrap()[0].clone();
    assert!(
        service.starts_with("org.kde.StatusNotifierItem-"),
        "{service}"
    );

    let l = wait_layout(&c, &service, |l| {
        let ls = labels(l);
        ls.len() >= 4 && ls[0] != "Starting"
    })
    .await;
    let ls = labels(&l);
    assert!(
        ls[0].starts_with("Syncing") || ls[0].starts_with("Connecting"),
        "{ls:?}"
    );
    assert!(ls[0].ends_with("no devices connected"), "{ls:?}");
    assert_eq!(
        &ls[1..],
        ["Send clipboard now", "Pause syncing", "Open Nibble Link"]
    );
    assert!(!ls.iter().any(|s| s.contains("Quit")));

    // Pause through the menu.
    let (pause_id, props) = find(&l, "Pause syncing");
    assert!(!toggled(&props));
    click(&c, &service, pause_id).await;
    let s = SettingsPoll::paused(&proxy, true).await;
    assert!(s.paused);
    let l = wait_layout(&c, &service, |l| {
        label(&find(l, "Paused").1).starts_with("Paused")
    })
    .await;
    assert!(toggled(&find(&l, "Pause syncing").1));
    // And back.
    click(&c, &service, pause_id).await;
    SettingsPoll::paused(&proxy, false).await;
    wait_layout(&c, &service, |l| !toggled(&find(l, "Pause syncing").1)).await;

    // Send now shows its result briefly (the fake clipboard holds nothing).
    let (send_id, _) = find(&l, "Send clipboard now");
    click(&c, &service, send_id).await;
    let l = wait_layout(&c, &service, |l| {
        labels(l)
            .iter()
            .any(|s| s.starts_with("Not sent:") || s == "Clipboard sent")
    })
    .await;
    assert!(!labels(&l).iter().any(|s| s.contains("secret")));
    wait_layout(&c, &service, |l| {
        !labels(l)
            .iter()
            .any(|s| s.starts_with("Not sent:") || s == "Clipboard sent")
    })
    .await;

    // The Tray setting removes and restores the item.
    let before = items.lock().unwrap().len();
    proxy
        .call::<_, _, ()>(
            "SetSettings",
            &HashMap::from([("Tray", Variant::Bool(false))]),
        )
        .await
        .unwrap();
    let gone = {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            if !name_has_owner(&c, &service).await {
                break true;
            }
            if tokio::time::Instant::now() > deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(gone, "item name released");
    proxy
        .call::<_, _, ()>(
            "SetSettings",
            &HashMap::from([("Tray", Variant::Bool(true))]),
        )
        .await
        .unwrap();
    assert!(
        common::until(WAIT, || items.lock().unwrap().len() > before).await,
        "item again"
    );
    let log = d.stop();
    assert!(!log.contains("ERROR"), "{log}");
}

struct SettingsPoll;
impl SettingsPoll {
    async fn paused(p: &Proxy<'_>, want: bool) -> SettingsDto {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let s: SettingsDto = p.call("GetSettings", &()).await.unwrap();
            if s.paused == want {
                return s;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "paused never became {want}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_watcher_the_daemon_runs_and_logs_once() {
    let Some(bus) = Bus::start() else { return };
    let c = client(&bus).await;
    let d = Daemon::start(&bus, &[]);
    let proxy = api(&c).await;
    // The API keeps answering and the settings still work.
    proxy
        .call::<_, _, ()>(
            "SetSettings",
            &HashMap::from([("Paused", Variant::Bool(true))]),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = d.stop();
    assert_eq!(log.matches("no StatusNotifierWatcher").count(), 1, "{log}");
    assert!(!log.contains("ERROR"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_tray_flag_registers_nothing() {
    let Some(bus) = Bus::start() else { return };
    let items = Arc::new(Mutex::new(Vec::new()));
    let c = client(&bus).await;
    c.object_server()
        .at(
            "/StatusNotifierWatcher",
            Watcher {
                items: items.clone(),
            },
        )
        .await
        .unwrap();
    c.request_name("org.kde.StatusNotifierWatcher")
        .await
        .unwrap();
    let d = Daemon::start(&bus, &["--no-tray"]);
    let _proxy = api(&c).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(items.lock().unwrap().is_empty());
    d.stop();
}

/// The window's application, as GApplication exports it.
struct Application {
    /// The activation token of each call.
    activated: Arc<Mutex<Vec<Option<String>>>>,
}

#[interface(name = "org.freedesktop.Application")]
impl Application {
    fn activate(&self, platform_data: HashMap<String, OwnedVariant>) {
        let token = platform_data
            .get("activation-token")
            .map(|t| <&str>::try_from(t).unwrap().to_owned());
        self.activated.lock().unwrap().push(token);
    }
}

/// "Open Nibble Link" asks the bus for the window; without such a service (a build that is not
/// installed) it starts `nibble-gtk` itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_goes_over_the_bus_and_falls_back_to_the_program() {
    let Some(bus) = Bus::isolated() else { return };
    // A `nibble-gtk` that only leaves a mark.
    let bin = tempfile::tempdir().unwrap();
    let mark = bin.path().join("spawned");
    let program = bin.path().join("nibble-gtk");
    std::fs::write(&program, format!("#!/bin/sh\n: > '{}'\n", mark.display())).unwrap();
    std::fs::set_permissions(
        &program,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();

    let items = Arc::new(Mutex::new(Vec::new()));
    let c = client(&bus).await;
    c.object_server()
        .at(
            "/StatusNotifierWatcher",
            Watcher {
                items: items.clone(),
            },
        )
        .await
        .unwrap();
    c.request_name("org.kde.StatusNotifierWatcher")
        .await
        .unwrap();
    let d = Daemon::start_with_path(&bus, &[], Some(bin.path()));
    assert!(common::until(WAIT, || !items.lock().unwrap().is_empty()).await);
    let service = items.lock().unwrap()[0].clone();
    let item = Proxy::new(
        &c,
        service.as_str(),
        "/StatusNotifierItem",
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();

    item.call::<_, _, ()>("Activate", &(0i32, 0i32))
        .await
        .unwrap();
    assert!(common::until(WAIT, || mark.exists()).await, "spawned");
    std::fs::remove_file(&mark).unwrap();

    let activated = Arc::new(Mutex::new(Vec::new()));
    let window = client(&bus).await;
    window
        .object_server()
        .at(
            "/io/github/mrgryzon/Nibble",
            Application {
                activated: activated.clone(),
            },
        )
        .await
        .unwrap();
    window
        .request_name("io.github.mrgryzon.Nibble")
        .await
        .unwrap();
    item.call::<_, _, ()>("Activate", &(0i32, 0i32))
        .await
        .unwrap();
    assert!(
        common::until(WAIT, || activated.lock().unwrap().len() == 1).await,
        "activated over the bus"
    );
    // With the panel's token the window may come to the front.
    item.call::<_, _, ()>("ProvideXdgActivationToken", &("token-1",))
        .await
        .unwrap();
    item.call::<_, _, ()>("Activate", &(0i32, 0i32))
        .await
        .unwrap();
    assert!(common::until(WAIT, || activated.lock().unwrap().len() == 2).await);
    assert_eq!(
        *activated.lock().unwrap(),
        [None, Some("token-1".to_owned())]
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!mark.exists(), "nothing was spawned beside it");
    d.stop();
}

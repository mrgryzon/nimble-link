// SPDX-License-Identifier: GPL-3.0-or-later
//! A stand-in for the desktop's notifications and file manager on a private bus, and `nibbled` as a
//! program beside it.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nibble_daemon::dbus::{BUS_NAME, INTERFACE, OBJECT_PATH};
use nibble_daemon::dto::SettingsDto;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedVariant, Proxy, Variant, interface};

use super::{Bus, WAIT, until};

#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub summary: String,
    pub body: String,
    pub actions: Vec<String>,
}

#[derive(Default, Clone)]
pub struct Desktop {
    pub shown: Arc<Mutex<Vec<Shown>>>,
    pub closed: Arc<Mutex<Vec<u32>>>,
    pub folders: Arc<Mutex<Vec<String>>>,
    /// The file manager refuses, so the portal is asked.
    pub no_file_manager: Arc<AtomicBool>,
    /// What the portal answers.
    pub portal_response: Arc<AtomicU32>,
    pub portal_calls: Arc<AtomicU32>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl Desktop {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: String,
        _replaces: u32,
        _icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _timeout: i32,
    ) -> u32 {
        let mut shown = self.shown.lock().unwrap();
        shown.push(Shown {
            summary,
            body,
            actions,
        });
        shown.len() as u32
    }
    fn close_notification(&self, id: u32) {
        self.closed.lock().unwrap().push(id);
    }
    #[zbus(signal)]
    async fn action_invoked(e: &SignalEmitter<'_>, id: u32, action: &str) -> zbus::Result<()>;
}

struct FileManager(Desktop);

#[interface(name = "org.freedesktop.FileManager1")]
impl FileManager {
    fn show_folders(&self, uris: Vec<String>, _startup_id: String) -> zbus::fdo::Result<()> {
        if self.0.no_file_manager.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("no".into()));
        }
        self.0.folders.lock().unwrap().extend(uris);
        Ok(())
    }
}

struct Portal(Desktop);

#[interface(name = "org.freedesktop.portal.OpenURI")]
impl Portal {
    async fn open_directory(
        &self,
        _parent: String,
        _fd: zbus::OwnedFd,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] c: &Connection,
    ) -> zbus::fdo::Result<zbus::OwnedObjectPath> {
        let sender = header.sender().unwrap().to_owned();
        let token: &str = options["handle_token"].downcast_ref().unwrap();
        let path = format!(
            "/org/freedesktop/portal/desktop/request/{}/{token}",
            sender.as_str().trim_start_matches(':').replace('.', "_")
        );
        self.0.portal_calls.fetch_add(1, Ordering::SeqCst);
        let response = self.0.portal_response.load(Ordering::SeqCst);
        c.emit_signal(
            Some(&sender),
            path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(response, HashMap::<&str, Variant<'_>>::new()),
        )
        .await?;
        Ok(zbus::ObjectPath::try_from(path).unwrap().into())
    }
}

const NOTIFICATIONS: &str = "/org/freedesktop/Notifications";

impl Desktop {
    pub async fn on(bus: &Bus) -> (Self, Connection) {
        let d = Desktop::default();
        let c = zbus::connection::Builder::address(bus.address.as_str())
            .serve_at(NOTIFICATIONS, d.clone())
            .serve_at("/org/freedesktop/FileManager1", FileManager(d.clone()))
            .serve_at("/org/freedesktop/portal/desktop", Portal(d.clone()))
            .name("org.freedesktop.Notifications")
            .name("org.freedesktop.FileManager1")
            .name("org.freedesktop.portal.Desktop")
            .build()
            .await
            .unwrap();
        (d, c)
    }

    /// The `n`th notification (from 1).
    pub async fn wait(&self, n: usize) -> Shown {
        assert!(
            until(WAIT, || self.shown.lock().unwrap().len() >= n).await,
            "notification {n}: {:?}",
            self.shown.lock().unwrap()
        );
        self.shown.lock().unwrap()[n - 1].clone()
    }

    /// Invoke `action` of notification `id`, once.
    pub async fn invoke(c: &Connection, id: u32, action: &str) {
        let e = SignalEmitter::new(c, NOTIFICATIONS).unwrap();
        Desktop::action_invoked(&e, id, action).await.unwrap();
    }

    /// Invoke `action` of notification `id` (a button's number, or `default`) until `done`: the
    /// daemon may not listen yet.
    pub async fn press(&self, c: &Connection, id: u32, action: &str, done: impl Fn() -> bool) {
        let e = SignalEmitter::new(c, NOTIFICATIONS).unwrap();
        for _ in 0..50 {
            Desktop::action_invoked(&e, id, action).await.unwrap();
            if until(Duration::from_millis(200), &done).await {
                return;
            }
        }
        panic!("the button did nothing");
    }
}

pub struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `nibbled` as a program: its notifications go to the bus in the environment.
pub fn nibbled(bus: &Bus, dir: &Path) -> Killed {
    let child = Command::new(env!("CARGO_BIN_EXE_nibbled"))
        .arg("--data-dir")
        .arg(dir)
        .args(["--backend", "fake", "--no-mdns", "--no-iface-filter"])
        .args(["--loopback-dev", "--dev-fast-dial", "--no-tray"])
        .args(["--bind", "127.0.0.1", "--port", "0", "--name", "b"])
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    Killed(child)
}

/// The daemon's API, once it answers.
pub async fn api(bus: &Bus) -> Proxy<'static> {
    let c = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .unwrap();
    let p = Proxy::new_owned(c, BUS_NAME, OBJECT_PATH, INTERFACE)
        .await
        .unwrap();
    for _ in 0..200 {
        if p.call::<_, _, SettingsDto>("GetSettings", &())
            .await
            .is_ok()
        {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no daemon on the bus");
}

pub async fn set(
    p: &Proxy<'_>,
    method: &str,
    peer: Option<&str>,
    key: &str,
    value: &str,
) -> zbus::Result<()> {
    let change = HashMap::from([(key, Variant::from(value))]);
    match peer {
        Some(id) => p.call(method, &(id, change)).await,
        None => p.call(method, &(change,)).await,
    }
}

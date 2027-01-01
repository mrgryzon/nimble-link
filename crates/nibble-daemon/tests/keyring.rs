// SPDX-License-Identifier: GPL-3.0-or-later
//! A keyring that is locked at login, against a fake Secret Service on a private bus
//! (gnome-keyring's own prompt needs a graphical prompter).

mod common;

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Bus, WAIT};
use nibble_daemon::daemon;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant, interface};

const COLLECTION: &str = "/org/freedesktop/secrets/collection/login";
const ITEM: &str = "/org/freedesktop/secrets/collection/login/identity";
const PROMPT: &str = "/org/freedesktop/secrets/prompt/p1";
const SESSION: &str = "/org/freedesktop/secrets/session/s1";

/// What the user does with the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Unlock,
    /// Unlock, after two prompts that the desktop could not show.
    UnlockThird,
    /// Cancel, after the time a person needs.
    Dismiss,
    Ignore,
}

#[derive(Debug)]
struct Keyring {
    locked: bool,
    answer: Answer,
    prompts: u32,
}

type Shared = Arc<Mutex<Keyring>>;

fn path(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p).unwrap()
}

struct Service(Shared);

#[interface(name = "org.freedesktop.Secret.Service")]
impl Service {
    fn open_session(
        &self,
        algorithm: &str,
        _input: OwnedVariant,
    ) -> zbus::fdo::Result<(OwnedVariant, OwnedObjectPath)> {
        if algorithm != "plain" {
            return Err(zbus::fdo::Error::NotSupported("plain only".into()));
        }
        let output = OwnedVariant::try_from(Variant::from("")).unwrap();
        Ok((output, path(SESSION)))
    }

    fn read_alias(&self, _name: &str) -> OwnedObjectPath {
        path(COLLECTION)
    }

    fn unlock(&self, _objects: Vec<OwnedObjectPath>) -> (Vec<OwnedObjectPath>, OwnedObjectPath) {
        if self.0.lock().unwrap().locked {
            (Vec::new(), path(PROMPT))
        } else {
            (vec![path(COLLECTION)], path("/"))
        }
    }
}

struct Collection(Shared);

#[interface(name = "org.freedesktop.Secret.Collection")]
impl Collection {
    #[zbus(property)]
    fn locked(&self) -> bool {
        self.0.lock().unwrap().locked
    }

    fn search_items(&self, attributes: HashMap<String, String>) -> Vec<OwnedObjectPath> {
        match attributes.get("key").map(String::as_str) {
            Some("identity") => vec![path(ITEM)],
            _ => Vec::new(),
        }
    }

    /// What the core writes on a start is taken and forgotten.
    fn create_item(
        &self,
        _properties: HashMap<String, OwnedVariant>,
        _secret: (OwnedObjectPath, Vec<u8>, Vec<u8>, String),
        _replace: bool,
    ) -> (OwnedObjectPath, OwnedObjectPath) {
        (path(ITEM), path("/"))
    }
}

struct Item;

#[interface(name = "org.freedesktop.Secret.Item")]
impl Item {
    fn get_secret(
        &self,
        session: OwnedObjectPath,
    ) -> ((OwnedObjectPath, Vec<u8>, Vec<u8>, String),) {
        let kind = "application/octet-stream".to_owned();
        ((session, Vec::new(), vec![7; 32], kind),)
    }
}

struct Prompt(Shared);

#[interface(name = "org.freedesktop.Secret.Prompt")]
impl Prompt {
    async fn prompt(
        &self,
        _window_id: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let answer = {
            let mut k = self.0.lock().unwrap();
            k.prompts += 1;
            let answer = match (k.answer, k.prompts) {
                (Answer::UnlockThird, 3) => Answer::Unlock,
                (a, _) => a,
            };
            k.locked = answer != Answer::Unlock;
            answer
        };
        if answer == Answer::Dismiss {
            tokio::time::sleep(Duration::from_millis(1200)).await;
        }
        if answer != Answer::Ignore {
            let unlocked = vec![path(COLLECTION)];
            let result = OwnedVariant::try_from(Variant::from(unlocked)).unwrap();
            Self::completed(&emitter, answer != Answer::Unlock, result).await?;
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn completed(
        emitter: &SignalEmitter<'_>,
        dismissed: bool,
        result: OwnedVariant,
    ) -> zbus::Result<()>;
}

/// Hints of the notifications shown.
#[derive(Clone, Default)]
struct Notifications(Arc<Mutex<Vec<HashMap<String, OwnedVariant>>>>);

#[interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: &str,
        _replaces: u32,
        _icon: &str,
        _summary: &str,
        _body: &str,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        _timeout: i32,
    ) -> u32 {
        self.0.lock().unwrap().push(hints);
        1
    }
}

async fn connect(bus: &Bus) -> Connection {
    zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .unwrap()
}

/// The fake service on `bus`; it takes its name after `delay`, as one still starting at login.
async fn keyring(bus: &Bus, answer: Answer, delay: Duration) -> (Connection, Shared) {
    let shared = Arc::new(Mutex::new(Keyring {
        locked: true,
        answer,
        prompts: 0,
    }));
    let c = connect(bus).await;
    let server = c.object_server();
    server
        .at("/org/freedesktop/secrets", Service(shared.clone()))
        .await
        .unwrap();
    server
        .at(COLLECTION, Collection(shared.clone()))
        .await
        .unwrap();
    server.at(ITEM, Item).await.unwrap();
    server.at(PROMPT, Prompt(shared.clone())).await.unwrap();
    let late = c.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        late.request_name("org.freedesktop.secrets").await.unwrap();
    });
    if delay.is_zero() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (c, shared)
}

/// A data directory whose marker says that `store` holds the identity.
fn data_dir(store: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    if let Some(store) = store {
        let marker = format!(r#"{{"device_id":"aaaaaaaaaaaaaaaaaaaaaaaaaa","store":"{store}"}}"#);
        std::fs::write(dir.path().join("identity.json"), marker).unwrap();
    }
    dir
}

/// `nibbled` as systemd runs it, with its notify socket.
struct Nibbled {
    child: Child,
    systemd: UnixDatagram,
    _socket: tempfile::TempDir,
}

impl Nibbled {
    fn start(bus: &Bus, data: &Path) -> Self {
        Self::start_on(bus, data, "sway")
    }

    fn start_on(bus: &Bus, data: &Path, desktop: &str) -> Self {
        let socket = tempfile::tempdir().unwrap();
        let systemd = UnixDatagram::bind(socket.path().join("notify")).unwrap();
        systemd.set_nonblocking(true).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_nibbled"))
            .arg("--data-dir")
            .arg(data)
            .args(["--backend", "fake", "--no-mdns", "--no-iface-filter"])
            .args(["--no-tray", "--loopback-dev", "--bind", "127.0.0.1"])
            .args(["--session-bus-address", &bus.address])
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("XDG_CURRENT_DESKTOP", desktop)
            .env("NOTIFY_SOCKET", socket.path().join("notify"))
            .env_remove("JOURNAL_STREAM")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            child,
            systemd,
            _socket: socket,
        }
    }

    /// Wait for a message to systemd that starts with `what`.
    async fn told_systemd(&self, what: &str) {
        let mut buffer = [0; 256];
        let found = common::until(WAIT, || {
            matches!(self.systemd.recv(&mut buffer), Ok(n) if buffer[..n].starts_with(what.as_bytes()))
        })
        .await;
        assert!(found, "systemd never heard {what}");
    }

    /// Exit status and log.
    async fn exit(mut self) -> (Option<i32>, String) {
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "nibbled did not exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut log = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        (status.code(), log)
    }

    fn terminate(&self) {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
    }
}

impl Drop for Nibbled {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlocked_at_the_prompt_it_starts() {
    let Some(bus) = Bus::isolated() else { return };
    // The service is not up yet when the daemon starts.
    let (_c, state) = keyring(&bus, Answer::Unlock, Duration::from_secs(1)).await;
    let data = data_dir(Some("secret-service"));
    let d = Nibbled::start(&bus, data.path());
    d.told_systemd("READY=1").await;
    assert_eq!(state.lock().unwrap().prompts, 1);
    d.terminate();
    assert_eq!(d.exit().await.0, Some(0));
}

/// GNOME Shell offers its prompt some time after the daemon starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_gnome_it_asks_only_once_the_shell_can_show_it() {
    let Some(bus) = Bus::isolated() else { return };
    let (c, state) = keyring(&bus, Answer::Unlock, Duration::ZERO).await;
    let data = data_dir(Some("secret-service"));
    let d = Nibbled::start_on(&bus, data.path(), "ubuntu:GNOME");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(state.lock().unwrap().prompts, 0);
    c.request_name("org.gnome.keyring.SystemPrompter")
        .await
        .unwrap();
    d.told_systemd("READY=1").await;
    assert_eq!(state.lock().unwrap().prompts, 1);
    d.terminate();
    assert_eq!(d.exit().await.0, Some(0));
}

/// At login the desktop may not be able to show the prompt yet; the service then reports it as
/// dismissed at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_nobody_saw_is_repeated() {
    let Some(bus) = Bus::isolated() else { return };
    let (_c, state) = keyring(&bus, Answer::UnlockThird, Duration::ZERO).await;
    let data = data_dir(Some("secret-service"));
    let d = Nibbled::start(&bus, data.path());
    d.told_systemd("READY=1").await;
    assert_eq!(state.lock().unwrap().prompts, 3);
    d.terminate();
    assert_eq!(d.exit().await.0, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismissed_it_exits_and_says_why() {
    let Some(bus) = Bus::isolated() else { return };
    let (_c, state) = keyring(&bus, Answer::Dismiss, Duration::ZERO).await;
    let shown = Notifications::default();
    let server = connect(&bus).await;
    server
        .object_server()
        .at("/org/freedesktop/Notifications", shown.clone())
        .await
        .unwrap();
    server
        .request_name("org.freedesktop.Notifications")
        .await
        .unwrap();
    let data = data_dir(Some("secret-service"));
    let (code, log) = Nibbled::start(&bus, data.path()).exit().await;
    assert_eq!(code, Some(i32::from(daemon::EXIT_IDENTITY)), "{log}");
    assert_eq!(state.lock().unwrap().prompts, 1);
    let shown = shown.0.lock().unwrap();
    assert_eq!(shown.len(), 1, "{log}");
    // GNOME Shell would drop it with the process if it named the application.
    assert!(!shown[0].contains_key("desktop-entry"));
    assert_eq!(u8::try_from(&*shown[0]["urgency"]).unwrap(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_waiting_systemd_waits_and_sigterm_stops_it() {
    let Some(bus) = Bus::isolated() else { return };
    let (_c, state) = keyring(&bus, Answer::Ignore, Duration::ZERO).await;
    let data = data_dir(Some("secret-service"));
    let d = Nibbled::start(&bus, data.path());
    d.told_systemd("EXTEND_TIMEOUT_USEC=30000000").await;
    assert!(common::until(WAIT, || state.lock().unwrap().prompts == 1).await);
    d.terminate();
    let asked = Instant::now();
    assert_eq!(d.exit().await.0, Some(0));
    assert!(asked.elapsed() < Duration::from_secs(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_prompt_times_out() {
    let Some(bus) = Bus::isolated() else { return };
    let (_c, state) = keyring(&bus, Answer::Ignore, Duration::ZERO).await;
    let data = data_dir(Some("secret-service"));
    let mut o = common::loopback(data.path(), "A");
    o.no_dbus = false;
    o.session_bus_address = Some(bus.address.clone());
    o.unlock_wait = Some(Duration::from_secs(1));
    let asked = Instant::now();
    let failed = daemon::start(o, None).await.expect_err("no identity");
    assert_eq!(failed.code, daemon::EXIT_IDENTITY, "{}", failed.msg);
    assert!(asked.elapsed() >= Duration::from_secs(1));
    assert_eq!(state.lock().unwrap().prompts, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_marker_saying_so_nothing_prompts() {
    let Some(bus) = Bus::isolated() else { return };
    let (_c, state) = keyring(&bus, Answer::Unlock, Duration::ZERO).await;
    // A first start: the locked keyring is passed over, as before.
    let data = data_dir(None);
    let d = Nibbled::start(&bus, data.path());
    d.told_systemd("READY=1").await;
    d.terminate();
    assert_eq!(d.exit().await.0, Some(0));
    // An identity that was in the file store.
    let data = data_dir(Some("file"));
    let (code, log) = Nibbled::start(&bus, data.path()).exit().await;
    assert_eq!(code, Some(i32::from(daemon::EXIT_IDENTITY)), "{log}");
    assert_eq!(state.lock().unwrap().prompts, 0);
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of the Avahi backend against a fake `org.freedesktop.Avahi` on a private D-Bus
//! (`dbus-daemon --session`). Skipped (with a message) if `dbus-daemon` is not installed.

use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nibble_crypto::{DiscKey, Identity, disc_tag, epoch_of};
use tokio::runtime::Runtime;
use zbus::object_server::ObjectServer;
use zbus::{Connection, fdo, interface};

use super::*;
use crate::matcher::PeerDiscKeys;

const NOW: u64 = 900 * 1000 + 10;

struct Bus {
    child: Child,
    addr: String,
}

impl Bus {
    fn start() -> Option<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take()?)
            .read_line(&mut line)
            .ok()?;
        Some(Self {
            child,
            addr: line.trim().to_owned(),
        })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Log = Arc<Mutex<Vec<String>>>;

struct FakeServer {
    log: Log,
}

fn push(log: &Log, s: String) {
    log.lock().unwrap().push(s);
}

#[interface(name = "org.freedesktop.Avahi.Server")]
impl FakeServer {
    fn get_state(&self) -> i32 {
        2
    }

    async fn entry_group_new(
        &self,
        #[zbus(object_server)] os: &ObjectServer,
    ) -> fdo::Result<zbus::OwnedObjectPath> {
        let n = self
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("EntryGroupNew"))
            .count();
        let path = format!("/Client0/EntryGroup{n}");
        push(&self.log, format!("EntryGroupNew {path}"));
        os.at(
            path.as_str(),
            FakeGroup {
                log: self.log.clone(),
                path: path.clone(),
            },
        )
        .await?;
        Ok(zbus::ObjectPath::try_from(path).unwrap().into())
    }

    async fn service_browser_new(
        &self,
        #[zbus(object_server)] os: &ObjectServer,
        iface: i32,
        proto: i32,
        ty: String,
        domain: String,
        flags: u32,
    ) -> fdo::Result<zbus::OwnedObjectPath> {
        let n = self
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("ServiceBrowserNew"))
            .count();
        let path = format!("/Client0/ServiceBrowser{n}");
        push(
            &self.log,
            format!("ServiceBrowserNew {path} {iface} {proto} {ty} '{domain}' {flags}"),
        );
        os.at(
            path.as_str(),
            FakeFree {
                log: self.log.clone(),
                path: path.clone(),
            },
        )
        .await?;
        Ok(zbus::ObjectPath::try_from(path).unwrap().into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn service_resolver_new(
        &self,
        #[zbus(object_server)] os: &ObjectServer,
        iface: i32,
        proto: i32,
        name: String,
        ty: String,
        domain: String,
        aproto: i32,
        flags: u32,
    ) -> fdo::Result<zbus::OwnedObjectPath> {
        let n = self
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("ServiceResolverNew"))
            .count();
        let path = format!("/Client0/ServiceResolver{n}");
        push(
            &self.log,
            format!(
                "ServiceResolverNew {path} {iface} {proto} {name} {ty} '{domain}' {aproto} {flags}"
            ),
        );
        os.at(
            path.as_str(),
            FakeResolver {
                log: self.log.clone(),
                path: path.clone(),
            },
        )
        .await?;
        Ok(zbus::ObjectPath::try_from(path).unwrap().into())
    }
}

struct FakeGroup {
    log: Log,
    path: String,
}

#[interface(name = "org.freedesktop.Avahi.EntryGroup")]
impl FakeGroup {
    #[allow(clippy::too_many_arguments)]
    fn add_service(
        &self,
        iface: i32,
        proto: i32,
        flags: u32,
        name: String,
        ty: String,
        domain: String,
        host: String,
        port: u16,
        txt: Vec<Vec<u8>>,
    ) {
        let txt: Vec<String> = txt
            .iter()
            .map(|t| String::from_utf8_lossy(t).into_owned())
            .collect();
        push(
            &self.log,
            format!(
                "AddService {} {iface} {proto} {flags} {name} {ty} '{domain}' {host} {port} {txt:?}",
                self.path
            ),
        );
    }

    fn add_address(&self, iface: i32, proto: i32, flags: u32, name: String, address: String) {
        push(
            &self.log,
            format!(
                "AddAddress {} {iface} {proto} {flags} {name} {address}",
                self.path
            ),
        );
    }

    fn commit(&self) {
        push(&self.log, format!("Commit {}", self.path));
    }

    fn free(&self) {
        push(&self.log, format!("Free {}", self.path));
    }
}

struct FakeFree {
    log: Log,
    path: String,
}

#[interface(name = "org.freedesktop.Avahi.ServiceBrowser")]
impl FakeFree {
    fn free(&self) {
        push(&self.log, format!("Free {}", self.path));
    }
}

struct FakeResolver {
    log: Log,
    path: String,
}

#[interface(name = "org.freedesktop.Avahi.ServiceResolver")]
impl FakeResolver {
    fn free(&self) {
        push(&self.log, format!("Free {}", self.path));
    }
}

struct Fake {
    conn: Connection,
    log: Log,
}

impl Fake {
    async fn start(addr: &str) -> Self {
        let log: Log = Arc::default();
        let conn = zbus::connection::Builder::address(addr)
            .name("org.freedesktop.Avahi")
            .serve_at("/", FakeServer { log: log.clone() })
            .build()
            .await
            .unwrap();
        Self { conn, log }
    }

    async fn emit<B>(&self, path: &str, iface: &str, member: &str, body: &B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.conn
            .emit_signal(None::<&str>, path, iface, member, body)
            .await
            .unwrap();
    }

    async fn shutdown(self) {
        self.conn.graceful_shutdown().await;
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Wait until some log line satisfies `f`; returns it.
    fn wait(&self, what: &str, f: impl Fn(&str) -> bool) -> String {
        let t = Instant::now();
        loop {
            if let Some(l) = self.log().into_iter().find(|l| f(l)) {
                return l;
            }
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "timed out waiting for {what}: {:?}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn addr(ip: [u8; 4], index: u32) -> OwnAddr {
    OwnAddr {
        ip: IpAddr::V4(Ipv4Addr::from(ip)),
        index: Some(index),
    }
}

fn cfg(bus: &Bus) -> AvahiConfig {
    AvahiConfig {
        bus_address: Some(bus.addr.clone()),
        fixed_addrs: Some(vec![addr([192, 168, 1, 5], 2)]),
        ..AvahiConfig::default()
    }
}

fn sink() -> (EventSink, mpsc::Receiver<DiscoveryEvent>) {
    let (tx, rx) = mpsc::channel();
    (
        Arc::new(move |e| {
            let _ = tx.send(e);
        }),
        rx,
    )
}

fn clock(now: u64) -> Arc<dyn Fn() -> u64 + Send + Sync> {
    Arc::new(move || now)
}

macro_rules! setup {
    ($bus:ident, $rt:ident) => {
        let Some($bus) = Bus::start() else {
            eprintln!("dbus-daemon not available: test skipped");
            return;
        };
        let $rt = Runtime::new().unwrap();
    };
}

#[test]
fn advertises_tag_host_and_rotates() {
    setup!(bus, rt);
    let fake = rt.block_on(Fake::start(&bus.addr));
    let (s, _rx) = sink();
    let mut be = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap();
    let key = DiscKey::generate();
    be.advertise(
        Advertisement {
            key: key.clone(),
            port: 40000,
        },
        NOW,
    )
    .unwrap();

    let tag = disc_tag(&key, epoch_of(NOW)).to_string();
    let svc = fake.wait("AddService", |l| l.starts_with("AddService"));
    assert_eq!(
        svc,
        format!(
            "AddService /Client0/EntryGroup0 2 0 0 {tag} _nibble._udp '' {tag}.local 40000 [\"v=1\"]"
        )
    );
    let a = fake.wait("AddAddress", |l| l.starts_with("AddAddress"));
    assert_eq!(
        a,
        format!("AddAddress /Client0/EntryGroup0 2 0 16 {tag}.local 192.168.1.5")
    );
    fake.wait("Commit", |l| l == "Commit /Client0/EntryGroup0");

    // Idempotent for the same key, port and epoch.
    be.advertise(
        Advertisement {
            key: key.clone(),
            port: 40000,
        },
        NOW + 5,
    )
    .unwrap();
    be.tick(NOW + 5).unwrap();
    assert_eq!(
        fake.log()
            .iter()
            .filter(|l| l.starts_with("EntryGroupNew"))
            .count(),
        1
    );

    // Epoch boundary: the new group is committed before the old one is freed.
    be.tick(NOW + 900).unwrap();
    let tag2 = disc_tag(&key, epoch_of(NOW + 900)).to_string();
    assert_ne!(tag, tag2);
    fake.wait("new tag", |l| {
        l.starts_with("AddService /Client0/EntryGroup1") && l.contains(&tag2)
    });
    fake.wait("Free", |l| l == "Free /Client0/EntryGroup0");
    let log = fake.log();
    let commit = log
        .iter()
        .position(|l| l == "Commit /Client0/EntryGroup1")
        .unwrap();
    let free = log
        .iter()
        .position(|l| l == "Free /Client0/EntryGroup0")
        .unwrap();
    assert!(commit < free, "{log:?}");

    // Withdrawing frees the group.
    be.stop_advertising();
    assert!(fake.log().contains(&"Free /Client0/EntryGroup1".to_owned()));
    be.stop();
}

#[test]
fn collision_registers_under_an_alternative_name() {
    setup!(bus, rt);
    let fake = rt.block_on(Fake::start(&bus.addr));
    let (s, _rx) = sink();
    let mut be = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap();
    let key = DiscKey::generate();
    be.advertise(
        Advertisement {
            key: key.clone(),
            port: 41000,
        },
        NOW,
    )
    .unwrap();
    fake.wait("Commit", |l| l == "Commit /Client0/EntryGroup0");
    // A signal from a group we do not own is ignored.
    rt.block_on(fake.emit(
        "/Client0/EntryGroup7",
        "org.freedesktop.Avahi.EntryGroup",
        "StateChanged",
        &(3i32, ""),
    ));
    rt.block_on(fake.emit(
        "/Client0/EntryGroup0",
        "org.freedesktop.Avahi.EntryGroup",
        "StateChanged",
        &(3i32, "Local name collision"),
    ));
    let tag = disc_tag(&key, epoch_of(NOW)).to_string();
    let svc = fake.wait("renamed", |l| {
        l.starts_with("AddService /Client0/EntryGroup1")
    });
    assert!(svc.contains(&format!(" {tag} (2) _nibble._udp ")), "{svc}");
    assert!(svc.contains(&format!(" {tag}-2.local ")), "{svc}");
    fake.wait("old group freed", |l| l == "Free /Client0/EntryGroup0");
    be.stop();
}

#[test]
fn browse_resolves_matching_instance_and_reports_loss() {
    setup!(bus, rt);
    let fake = rt.block_on(Fake::start(&bus.addr));
    let (s, rx) = sink();
    let mut be = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap();
    let key = DiscKey::generate();
    let peer = Identity::generate().device_id();
    be.set_peers(vec![PeerDiscKeys::new(peer, key.clone())]);
    be.browse().unwrap();
    be.browse().unwrap();
    let b = fake.wait("browser", |l| l.starts_with("ServiceBrowserNew"));
    assert_eq!(
        b,
        "ServiceBrowserNew /Client0/ServiceBrowser0 -1 0 _nibble._udp '' 0"
    );

    let tag = disc_tag(&key, epoch_of(NOW)).to_string();
    let item = (2i32, 0i32, tag.as_str(), "_nibble._udp", "local", 0u32);
    let br = "/Client0/ServiceBrowser0";
    rt.block_on(fake.emit(br, "org.freedesktop.Avahi.ServiceBrowser", "ItemNew", &item));
    // A stranger is resolved too (the peer set may change later) but yields no event.
    let other = (
        2i32,
        0i32,
        "zzzzzzzzzzzzzzzz",
        "_nibble._udp",
        "local",
        0u32,
    );
    rt.block_on(fake.emit(
        br,
        "org.freedesktop.Avahi.ServiceBrowser",
        "ItemNew",
        &other,
    ));
    let r = fake.wait("resolver", |l| l.contains(&format!(" {tag} _nibble._udp")));
    assert!(
        r.starts_with("ServiceResolverNew /Client0/ServiceResolver0 2 0 "),
        "{r}"
    );
    assert!(r.ends_with("'' 0 0"), "{r}");

    let found = |path: &str, address: &str, port: u16| {
        rt.block_on(fake.emit(
            path,
            "org.freedesktop.Avahi.ServiceResolver",
            "Found",
            &(
                2i32,
                0i32,
                tag.as_str(),
                "_nibble._udp",
                "local",
                "host.local",
                0i32,
                address,
                port,
                vec![b"v=1".to_vec()],
                0u32,
            ),
        ));
    };
    // Not local scope, loopback and wrong-resolver announcements are dropped.
    found("/Client0/ServiceResolver0", "8.8.8.8", 4000);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    found("/Client0/ServiceResolver9", "192.168.1.9", 4000);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    found("/Client0/ServiceResolver0", "192.168.1.9", 4000);
    match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        DiscoveryEvent::Resolved { peer: p, addrs, .. } => {
            assert_eq!(p, peer);
            assert_eq!(
                addrs,
                vec!["192.168.1.9:4000".parse::<SocketAddr>().unwrap()]
            );
        }
        e => panic!("{e:?}"),
    }
    rt.block_on(fake.emit(
        br,
        "org.freedesktop.Avahi.ServiceBrowser",
        "ItemRemove",
        &item,
    ));
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), DiscoveryEvent::Lost { peer: p, .. } if p == peer)
    );
    fake.wait("resolver freed", |l| l == "Free /Client0/ServiceResolver0");
    be.stop();
    assert!(
        fake.log()
            .contains(&"Free /Client0/ServiceBrowser0".to_owned())
    );
}

#[test]
fn survives_an_avahi_restart() {
    setup!(bus, rt);
    let fake = rt.block_on(Fake::start(&bus.addr));
    let (s, rx) = sink();
    let mut be = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap();
    let key = DiscKey::generate();
    let peer = Identity::generate().device_id();
    be.set_peers(vec![PeerDiscKeys::new(peer, key.clone())]);
    be.browse().unwrap();
    be.advertise(
        Advertisement {
            key: key.clone(),
            port: 42000,
        },
        NOW,
    )
    .unwrap();
    fake.wait("Commit", |l| l == "Commit /Client0/EntryGroup0");
    let tag = disc_tag(&key, epoch_of(NOW)).to_string();
    rt.block_on(fake.emit(
        "/Client0/ServiceBrowser0",
        "org.freedesktop.Avahi.ServiceBrowser",
        "ItemNew",
        &(2i32, 0i32, tag.as_str(), "_nibble._udp", "local", 0u32),
    ));
    fake.wait("resolver", |l| l.starts_with("ServiceResolverNew"));
    rt.block_on(fake.emit(
        "/Client0/ServiceResolver0",
        "org.freedesktop.Avahi.ServiceResolver",
        "Found",
        &(
            2i32,
            0i32,
            tag.as_str(),
            "_nibble._udp",
            "local",
            "h.local",
            0i32,
            "192.168.1.9",
            4000u16,
            Vec::<Vec<u8>>::new(),
            0u32,
        ),
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        DiscoveryEvent::Resolved { .. }
    ));

    // The daemon goes away: everything it knew is lost.
    rt.block_on(fake.shutdown());
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        DiscoveryEvent::Lost { .. }
    ));
    // And comes back: we register and browse again.
    let fake2 = rt.block_on(Fake::start(&bus.addr));
    fake2.wait("browser again", |l| l.starts_with("ServiceBrowserNew"));
    fake2.wait("service again", |l| {
        l.starts_with("AddService") && l.contains(&tag)
    });
    fake2.wait("commit again", |l| l.starts_with("Commit"));
    be.stop();
}

#[test]
fn pairing_window_is_announced_and_found() {
    setup!(bus, rt);
    let fake = rt.block_on(Fake::start(&bus.addr));
    let (s, rx) = sink();
    let mut be = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap();
    let adv = PairingAdvertisement {
        instance: DiscTag::random(),
        name: "My PC".into(),
        kind: "laptop".into(),
        port: 42000,
    };
    be.advertise_pairing(Some(adv.clone())).unwrap();
    be.advertise_pairing(Some(adv.clone())).unwrap();
    let i = adv.instance.as_str();
    let svc = fake.wait("AddService", |l| l.starts_with("AddService"));
    assert_eq!(
        svc,
        format!(
            "AddService /Client0/EntryGroup0 2 0 0 {i} _nibble-pair._udp '' {i}.local 42000 [\"v=2\", \"n=My PC\", \"k=laptop\"]"
        )
    );
    be.browse_pairing(true).unwrap();
    let b = fake.wait("browser", |l| l.starts_with("ServiceBrowserNew"));
    assert!(b.contains(" _nibble-pair._udp "), "{b}");

    let label = "abcdefghijklmnop";
    let item = (2i32, 0i32, label, "_nibble-pair._udp", "local", 0u32);
    let br = "/Client0/ServiceBrowser0";
    rt.block_on(fake.emit(br, IF_BROWSER, "ItemNew", &item));
    fake.wait("resolver", |l| {
        l.contains(&format!(" {label} _nibble-pair._udp"))
    });
    let found = |txt: &[&[u8]]| {
        let txt: Vec<Vec<u8>> = txt.iter().map(|t| t.to_vec()).collect();
        rt.block_on(fake.emit(
            "/Client0/ServiceResolver0",
            IF_RESOLVER,
            "Found",
            &(
                2i32,
                0i32,
                label,
                "_nibble-pair._udp",
                "local",
                "h.local",
                0i32,
                "192.168.1.9",
                4000u16,
                txt,
                0u32,
            ),
        ));
    };
    found(&[b"v=9", b"n=other version"]);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    found(&[b"flag", b"v=2", b"n=Phone=1\n", b"k=phone"]);
    match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
        DiscoveryEvent::PairingFound(d) => {
            assert_eq!(
                (d.instance.as_str(), d.name.as_str(), d.kind.as_str()),
                (label, "Phone=1", "phone")
            );
            assert_eq!(d.addrs, ["192.168.1.9:4000".parse::<SocketAddr>().unwrap()]);
        }
        e => panic!("{e:?}"),
    }
    rt.block_on(fake.emit(br, IF_BROWSER, "ItemRemove", &item));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        DiscoveryEvent::PairingLost { instance } if instance.as_str() == label
    ));

    // After a restart of Avahi both are back; closing the window ends the announcement.
    rt.block_on(fake.shutdown());
    let fake = rt.block_on(Fake::start(&bus.addr));
    fake.wait("service again", |l| {
        l.starts_with("AddService") && l.contains(i)
    });
    fake.wait("browser again", |l| l.starts_with("ServiceBrowserNew"));
    be.advertise_pairing(None).unwrap();
    be.browse_pairing(false).unwrap();
    for gone in ["/Client0/EntryGroup0", "/Client0/ServiceBrowser0"] {
        assert!(fake.log().contains(&format!("Free {gone}")), "{gone}");
    }
    be.stop();
}

#[test]
fn needs_a_running_avahi() {
    setup!(bus, rt);
    let _ = &rt;
    let (s, _rx) = sink();
    let e = AvahiBackend::with_clock(cfg(&bus), s, clock(NOW)).unwrap_err();
    assert!(e.to_string().contains("not running"), "{e}");
    let (s, _rx) = sink();
    let bad = AvahiConfig {
        bus_address: Some("unix:path=/nonexistent/nibble-bus".into()),
        ..AvahiConfig::default()
    };
    assert!(AvahiBackend::with_clock(bad, s, clock(NOW)).is_err());
}

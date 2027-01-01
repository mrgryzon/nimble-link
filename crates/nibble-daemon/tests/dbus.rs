// SPDX-License-Identifier: GPL-3.0-or-later
//! The D-Bus API on private session buses (`dbus-daemon --session`): single instance,
//! introspection = the checked-in XML, the same-user check, settings, errors, and pairing two
//! daemons through D-Bus only.
//!
//! Set `NIBBLE_WRITE_DBUS_XML=1` to rewrite `dbus/io.github.mrgryzon.Nibble.Daemon1.xml` from
//! the live introspection (then review the diff).

mod common;

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Bus, Counting, SeqConnector, WAIT, loopback, until};
use futures_util::{FutureExt, StreamExt};
use nibble_clipboard::{BoxFuture, FakeBackend};
use nibble_daemon::daemon::{self, EXIT_NAME_TAKEN, Options, Running};
use nibble_daemon::dbus::{BUS_NAME, INTERFACE, INTROSPECTION_XML, OBJECT_PATH, UidLookup};
use nibble_daemon::dto::{
    DiagnosticsDto, IdentityDto, NetworkDto, PairingDto, PeerDto, SettingsDto,
};
use nibble_daemon::wheretosync::NetworkSource;
use nibble_platform_linux::Network;
use zbus::{Connection, MatchRule, MessageStream, Proxy, Variant};

fn opts(dir: &Path, name: &str, bus: &Bus) -> Options {
    Options {
        no_dbus: false,
        session_bus_address: Some(bus.address.clone()),
        ..loopback(dir, name)
    }
}

async fn client(bus: &Bus) -> (Connection, Proxy<'static>) {
    let c = zbus::connection::Builder::address(bus.address.as_str())
        .build()
        .await
        .unwrap();
    // Uncached: the proxy updates its cache in a task of its own, maybe after a call returned.
    let p = zbus::proxy::Builder::new(&c)
        .destination(BUS_NAME)
        .path(OBJECT_PATH)
        .interface(INTERFACE)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    (c, p)
}

fn error_name(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(n, _, _) => n.as_str().to_owned(),
        e => format!("{e:?}"),
    }
}

struct Node {
    run: Running,
    _fake: Counting,
    _dir: tempfile::TempDir,
}

async fn node(bus: &Bus, name: &str) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let fake = Counting::new(FakeBackend::new());
    let run = daemon::start(opts(dir.path(), name, bus), Some(SeqConnector::one(&fake)))
        .await
        .expect("daemon starts");
    Node {
        run,
        _fake: fake,
        _dir: dir,
    }
}

/// The `<interface name="…Daemon1">` element, one trimmed line per line.
fn interface_block(xml: &str) -> Vec<String> {
    let start = xml
        .find(&format!("<interface name=\"{INTERFACE}\">"))
        .expect("interface element");
    let end = start + xml[start..].find("</interface>").expect("end") + "</interface>".len();
    xml[start..end]
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_instance_and_introspection_matches_the_xml() {
    let Some(bus) = Bus::start() else { return };
    let a = node(&bus, "a").await;

    // A second daemon (another data directory) on the same bus exits, and never touched the
    // clipboard.
    let dir = tempfile::tempdir().unwrap();
    let fake = Counting::new(FakeBackend::new());
    let conn = SeqConnector::one(&fake);
    let e = daemon::start(opts(dir.path(), "b", &bus), Some(conn.clone()))
        .await
        .expect_err("name taken");
    assert_eq!(e.code, EXIT_NAME_TAKEN, "{e}");
    assert!(e.msg.contains(BUS_NAME));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        conn.connects(),
        0,
        "the second instance never connected a backend"
    );

    let (c, _) = client(&bus).await;
    let intro = zbus::fdo::IntrospectableProxy::builder(&c)
        .destination(BUS_NAME)
        .path(OBJECT_PATH)
        .build()
        .await
        .unwrap();
    let live = intro.introspect().await.unwrap();
    if std::env::var_os("NIBBLE_WRITE_DBUS_XML").is_some() {
        let block = interface_block(&live);
        let mut out = String::from(XML_HEAD);
        let mut depth = 1usize;
        let mut comment = false;
        for l in &block {
            if l.starts_with("</") {
                depth -= 1;
            }
            let body = comment && l != "-->";
            out.push_str(&"  ".repeat(depth + usize::from(body)));
            out.push_str(l);
            out.push('\n');
            if l.starts_with("<!--") {
                comment = !l.ends_with("-->");
            } else if l == "-->" {
                comment = false;
            } else if !comment && l.starts_with('<') && !l.starts_with("</") && !l.ends_with("/>") {
                depth += 1;
            }
        }
        out.push_str("</node>\n");
        std::fs::write(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/dbus/io.github.mrgryzon.Nibble.Daemon1.xml"
            ),
            out,
        )
        .unwrap();
    }
    assert_eq!(
        interface_block(&live),
        interface_block(INTROSPECTION_XML),
        "dbus/io.github.mrgryzon.Nibble.Daemon1.xml is out of date (NIBBLE_WRITE_DBUS_XML=1)"
    );
    a.run.shutdown().await;
}

const XML_HEAD: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!--
  io.github.mrgryzon.Nibble.Daemon1: the API of nibbled on the session bus, object
  /io/github/mrgryzon/Nibble/Daemon1. Reference: docs/desktop/dbus-api.md.
  Checked against the live introspection by crates/nibble-daemon/tests/dbus.rs.
-->
<node>
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_properties_and_errors() {
    let Some(bus) = Bus::start() else { return };
    let a = node(&bus, "a").await;
    let (_c, p) = client(&bus).await;

    let id: IdentityDto = p.get_property("Identity").await.unwrap();
    assert_eq!(
        id.device_id,
        a.run.daemon.core().identity().device_id.to_string()
    );
    assert_eq!(id.name, "a");
    assert_eq!(p.get_property::<String>("Status").await.unwrap(), "running");
    assert_eq!(p.get_property::<String>("Backend").await.unwrap(), "fake");
    let port: u16 = p.get_property("ListeningPort").await.unwrap();
    assert!(port > 0);
    let addrs: Vec<String> = p.get_property("ListeningAddresses").await.unwrap();
    assert_eq!(addrs, vec![format!("127.0.0.1:{port}")]);
    assert_eq!(
        p.get_property::<String>("BackendState").await.unwrap(),
        "running"
    );
    assert!(!p.get_property::<bool>("Paused").await.unwrap());

    let s: SettingsDto = p.call("GetSettings", &()).await.unwrap();
    assert_eq!(s.name, "a");
    assert_eq!(s.text_cap_bytes, 1 << 20);
    assert!(!s.sync_sensitive && !s.paused);

    let change = HashMap::from([
        ("Paused", Variant::from(true)),
        ("Name", Variant::from("renamed")),
        ("TextCapBytes", Variant::from(4096u32)),
    ]);
    let () = p.call("SetSettings", &(change,)).await.unwrap();
    let s: SettingsDto = p.call("GetSettings", &()).await.unwrap();
    assert!(s.paused);
    assert_eq!(s.text_cap_bytes, 4096);
    assert!(until(WAIT, || a.run.daemon.core().settings().name == "renamed").await);
    assert!(p.get_property::<bool>("Paused").await.unwrap());
    assert!(until(WAIT, || a.run.daemon.listening_port() == 0).await);
    let () = p.call("SetPaused", &(false,)).await.unwrap();
    assert!(!a.run.daemon.paused());
    // Listening again; on another port, as the test asks for any.
    assert!(until(WAIT, || a.run.daemon.listening_port() != 0).await);
    let port = a.run.daemon.listening_port();

    let bad = [
        (
            HashMap::from([("Bogus", Variant::from(true))]),
            "InvalidArgument",
        ),
        (
            HashMap::from([("Paused", Variant::from("yes"))]),
            "InvalidArgument",
        ),
        (
            HashMap::from([("TextCapBytes", Variant::from(5u32))]),
            "InvalidSetting",
        ),
        (
            HashMap::from([("Backend", Variant::from("wayland"))]),
            "InvalidSetting",
        ),
        (
            HashMap::from([("ExtraLocalPrefixes", Variant::from(vec!["0.0.0.0/0"]))]),
            "InvalidSetting",
        ),
    ];
    for (change, want) in bad {
        let e = p
            .call::<_, _, ()>("SetSettings", &(change,))
            .await
            .unwrap_err();
        assert_eq!(
            error_name(&e),
            format!("io.github.mrgryzon.Nibble.Error.{want}")
        );
    }
    // All or nothing: the failed calls changed nothing.
    let s: SettingsDto = p.call("GetSettings", &()).await.unwrap();
    assert_eq!(s.text_cap_bytes, 4096);
    assert!(s.extra_local_prefixes.is_empty());

    let unknown = nibble_core::DeviceId::from_bytes(&[3; 16])
        .unwrap()
        .to_string();
    for (method, arg, want) in [
        ("Peer", "not-an-id", "InvalidArgument"),
        ("Peer", unknown.as_str(), "UnknownPeer"),
        ("Unpair", unknown.as_str(), "UnknownPeer"),
        ("PairFromLink", "http://example.com", "InvalidLink"),
    ] {
        let e = p.call::<_, _, ()>(method, &(arg,)).await.unwrap_err();
        assert_eq!(
            error_name(&e),
            format!("io.github.mrgryzon.Nibble.Error.{want}"),
            "{method}"
        );
    }
    let e = p
        .call::<_, _, ()>("AddManualAddress", &("", "8.8.8.8:1"))
        .await
        .unwrap_err();
    assert_eq!(
        error_name(&e),
        "io.github.mrgryzon.Nibble.Error.InvalidAddress"
    );
    let () = p
        .call("AddManualAddress", &("", "127.0.0.1:50000"))
        .await
        .unwrap();
    // The fake clipboard is empty.
    let e = p
        .call::<_, _, ()>("SendClipboardNow", &())
        .await
        .unwrap_err();
    assert_eq!(error_name(&e), "io.github.mrgryzon.Nibble.Error.Refused");

    let d: DiagnosticsDto = p.call("Diagnostics", &()).await.unwrap();
    assert!(d.running);
    assert_eq!(d.listening_port, port);
    assert_eq!(d.backend, "fake");
    assert_eq!(d.backend_state, "running");
    assert_eq!(d.secret_store, "file", "no Secret Service on a private bus");
    assert!(d.interface_filter);
    assert!(d.interfaces.iter().all(|i| !i.starts_with("lo ")));
    assert_eq!(d.clipboard.get("Captured"), Some(&0));
    let peers: Vec<PeerDto> = p.call("Peers", &()).await.unwrap();
    assert!(peers.is_empty());
    a.run.shutdown().await;
}

/// A UID lookup that says every caller is another user.
struct OtherUser;

impl UidLookup for OtherUser {
    fn uid_of<'a>(&'a self, _sender: &'a str) -> BoxFuture<'a, Result<u32, String>> {
        Box::pin(async { Ok(nibble_daemon::dbus::Access::current_uid().wrapping_add(1)) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callers_of_another_user_are_refused() {
    let Some(bus) = Bus::start() else { return };
    let dir = tempfile::tempdir().unwrap();
    let fake = Counting::new(FakeBackend::new());
    let run = daemon::start_with(
        opts(dir.path(), "a", &bus),
        Some(SeqConnector::one(&fake)),
        Some(Arc::new(OtherUser)),
    )
    .await
    .unwrap();
    let (_c, p) = client(&bus).await;
    let denied = "io.github.mrgryzon.Nibble.Error.AccessDenied";
    for m in [
        "Peers",
        "FileTransfers",
        "OpenPairingWindow",
        "OpenPairingCode",
        "StartFindingDevices",
        "StopFindingDevices",
        "CancelPairing",
        "GetSettings",
        "Diagnostics",
        "SendClipboardNow",
        "WaitingClips",
    ] {
        let e = p.call::<_, _, ()>(m, &()).await.unwrap_err();
        assert_eq!(error_name(&e), denied, "{m}");
    }
    let e = p.call::<_, _, ()>("SetPaused", &(true,)).await.unwrap_err();
    assert_eq!(error_name(&e), denied);
    assert!(!run.daemon.paused());
    let e = p
        .call::<_, _, ()>("PairFromLink", &("nibble://pair?v=1",))
        .await
        .unwrap_err();
    assert_eq!(error_name(&e), denied);
    let e = p
        .call::<_, _, ()>("PairFromCode", &(vec!["127.0.0.1:1"], "12345678"))
        .await
        .unwrap_err();
    assert_eq!(error_name(&e), denied);
    let e = p
        .call::<_, _, ()>("SendFiles", &("x", vec!["/etc/hostname"]))
        .await
        .unwrap_err();
    assert_eq!(error_name(&e), denied);
    for m in [
        "WaitingClipText",
        "WaitingClipImage",
        "TakeClip",
        "DiscardClip",
    ] {
        let e = p.call::<_, _, ()>(m, &("x.1",)).await.unwrap_err();
        assert_eq!(error_name(&e), denied, "{m}");
    }
    let e = p.call::<_, _, ()>("CancelFiles", &(1u64,)).await;
    assert_eq!(error_name(&e.unwrap_err()), denied);
    let e = p.call::<_, _, ()>("AnswerFiles", &(1u64, true)).await;
    assert_eq!(error_name(&e.unwrap_err()), denied);
    // Property reads too (the proxy caches nothing: uncached reads go to the daemon).
    let props = zbus::fdo::PropertiesProxy::builder(p.connection())
        .destination(BUS_NAME)
        .path(OBJECT_PATH)
        .build()
        .await
        .unwrap();
    let iface = zbus::names::InterfaceName::try_from(INTERFACE).unwrap();
    assert!(props.get(iface.clone(), "Identity").await.is_err());
    // zbus's GetAll drops properties whose getter fails, so the caller gets nothing of ours
    // (at most the constant version).
    let all = props.get_all(iface.clone()).await.unwrap_or_default();
    assert!(
        all.keys().all(|k| k == "Version"),
        "GetAll leaked {:?}",
        all.keys().collect::<Vec<_>>()
    );
    run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_two_daemons_over_dbus() {
    let (Some(bus_a), Some(bus_b)) = (Bus::start(), Bus::start()) else {
        return;
    };
    let a = node(&bus_a, "a").await;
    let b = node(&bus_b, "b").await;
    let (ca, pa) = client(&bus_a).await;
    let (cb, pb) = client(&bus_b).await;
    let a_id = a.run.daemon.core().identity().device_id.to_string();
    let b_id = b.run.daemon.core().identity().device_id.to_string();

    // Record every signal of the interface on both buses.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(INTERFACE)
        .build()
        .unwrap();
    let mut sa = MessageStream::for_match_rule(rule.clone(), &ca, NonZeroUsize::new(256))
        .await
        .unwrap();
    let mut sb = MessageStream::for_match_rule(rule, &cb, NonZeroUsize::new(256))
        .await
        .unwrap();

    let (link, expires): (String, u32) = pa.call("OpenPairingWindow", &()).await.unwrap();
    assert!(link.starts_with("nibble://pair"));
    assert!(expires > 0 && expires <= 120);
    let handle: u64 = pb.call("PairFromLink", &(link.as_str(),)).await.unwrap();
    assert!(handle > 0);

    let connected =
        |peers: &[PeerDto], id: &str| peers.iter().any(|p| p.id == id && p.state == "connected");
    let mut ok = false;
    for _ in 0..(WAIT.as_millis() / 100) {
        let peers_a: Vec<PeerDto> = pa.call("Peers", &()).await.unwrap();
        let peers_b: Vec<PeerDto> = pb.call("Peers", &()).await.unwrap();
        if connected(&peers_a, &b_id) && connected(&peers_b, &a_id) {
            assert_eq!(peers_a[0].name, "b");
            assert_eq!(
                (peers_a[0].send.as_str(), peers_a[0].receive.as_str()),
                ("auto", "auto")
            );
            assert!(!peers_a[0].send_sensitive);
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ok, "both daemons report the peer");
    let one: PeerDto = pa.call("Peer", &(b_id.as_str(),)).await.unwrap();
    assert_eq!(one.fingerprint_short.len(), 9);

    // Grants round trip: words for the two directions, and nothing else.
    for (key, value) in [
        ("Send", Variant::from("sometimes")),
        ("Receive", Variant::from("manual")),
        ("Receive", Variant::from(false)),
    ] {
        let g = HashMap::from([(key, value)]);
        let e = pa
            .call::<_, _, ()>("SetPeerGrants", &(b_id.as_str(), g))
            .await
            .unwrap_err();
        assert_eq!(
            error_name(&e),
            "io.github.mrgryzon.Nibble.Error.InvalidArgument",
            "{key}"
        );
    }
    let g = HashMap::from([
        ("Send", Variant::from("manual")),
        ("Receive", Variant::from("ask")),
    ]);
    let () = pa.call("SetPeerGrants", &(b_id.as_str(), g)).await.unwrap();
    let modes = |p: &PeerDto| (p.send.clone(), p.receive.clone());
    let mut last = Default::default();
    for _ in 0..(WAIT.as_millis() / 100) {
        let p: PeerDto = pa.call("Peer", &(b_id.as_str(),)).await.unwrap();
        last = modes(&p);
        if last == ("manual".to_owned(), "ask".to_owned()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(last, ("manual".to_owned(), "ask".to_owned()));

    // Quick partial changes: none undoes an earlier one.
    for i in 0..26 {
        let on = i % 2 == 0;
        for (key, value) in [
            ("Send", Variant::from(if on { "auto" } else { "never" })),
            ("Receive", Variant::from(if on { "auto" } else { "never" })),
            ("SendSensitive", Variant::from(on)),
            ("ReceiveSensitive", Variant::from(on)),
        ] {
            let g = HashMap::from([(key, value)]);
            let () = pa.call("SetPeerGrants", &(b_id.as_str(), g)).await.unwrap();
        }
    }
    let g = HashMap::from([("Receive", Variant::from("auto"))]);
    let () = pa.call("SetPeerGrants", &(b_id.as_str(), g)).await.unwrap();
    let flags = |p: &PeerDto| {
        (
            p.send.clone(),
            p.receive.clone(),
            p.send_sensitive,
            p.receive_sensitive,
        )
    };
    let want = ("never".to_owned(), "auto".to_owned(), false, false);
    let mut last = Default::default();
    for _ in 0..(WAIT.as_millis() / 100) {
        let p: PeerDto = pa.call("Peer", &(b_id.as_str(),)).await.unwrap();
        last = flags(&p);
        if last == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(last, want);

    // Signals: pairing and peer updates arrived; none of them carries the link.
    let mut seen_a = Vec::new();
    let mut seen_b = Vec::new();
    let drain = |s: &mut MessageStream, out: &mut Vec<(String, Vec<u8>)>| {
        while let Some(Some(Ok(m))) = s.next().now_or_never() {
            let member = m
                .header()
                .member()
                .map(|n| n.as_str().to_owned())
                .unwrap_or_default();
            out.push((member, m.data().bytes().to_vec()));
        }
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    drain(&mut sa, &mut seen_a);
    drain(&mut sb, &mut seen_b);
    let has = |v: &[(String, Vec<u8>)], m: &str| v.iter().any(|(n, _)| n == m);
    assert!(has(&seen_a, "PairingUpdate"), "{:?}", names(&seen_a));
    assert!(has(&seen_a, "PeerChanged"));
    assert!(has(&seen_b, "PairingUpdate"));
    assert!(has(&seen_b, "PeerChanged"));
    for (n, body) in seen_a.iter().chain(&seen_b) {
        assert!(
            !contains(body, b"nibble://pair") && !contains(body, link.as_bytes()),
            "signal {n} carries the pairing link"
        );
    }

    // Unpair over D-Bus: both sides drop the peer.
    let () = pa.call("Unpair", &(b_id.as_str(),)).await.unwrap();
    let mut gone = false;
    for _ in 0..(WAIT.as_millis() / 100) {
        let peers_a: Vec<PeerDto> = pa.call("Peers", &()).await.unwrap();
        let peers_b: Vec<PeerDto> = pb.call("Peers", &()).await.unwrap();
        if peers_a.is_empty() && peers_b.is_empty() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "unpaired on both sides");
    a.run.shutdown().await;
    b.run.shutdown().await;
}

/// Codes over D-Bus: three wrong ones, each followed by a new code for the owner only, then
/// the lockout, which a link does not have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_with_a_code_over_dbus() {
    let (Some(bus_a), Some(bus_b)) = (Bus::start(), Bus::start()) else {
        return;
    };
    let a = node(&bus_a, "a").await;
    let b = node(&bus_b, "b").await;
    let (ca, pa) = client(&bus_a).await;
    let (cc, _pc) = client(&bus_a).await;
    let (_cb, pb) = client(&bus_b).await;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(INTERFACE)
        .build()
        .unwrap();
    let queue = NonZeroUsize::new(256);
    let mut owner = MessageStream::for_match_rule(rule.clone(), &ca, queue)
        .await
        .unwrap();
    let mut other = MessageStream::for_match_rule(rule, &cc, queue)
        .await
        .unwrap();
    let to = vec![
        a.run
            .daemon
            .core()
            .diagnostics()
            .local_addr
            .unwrap()
            .to_string(),
    ];

    for (addrs, code, name) in [
        (to.clone(), "1234", "InvalidCode"),
        (vec![], "12345678", "InvalidAddress"),
        (
            vec!["example.org:1".to_owned()],
            "12345678",
            "InvalidAddress",
        ),
    ] {
        let e = pb
            .call::<_, _, u64>("PairFromCode", &(addrs, code))
            .await
            .unwrap_err();
        assert_eq!(
            error_name(&e),
            format!("io.github.mrgryzon.Nibble.Error.{name}")
        );
    }
    let secs: u32 = pb.call("StartFindingDevices", &()).await.unwrap();
    assert!(secs > 0);
    let () = pb.call("StopFindingDevices", &()).await.unwrap();

    // The window it replaces must not take the new window's owner with it.
    let _: (String, u32) = pa.call("OpenPairingWindow", &()).await.unwrap();
    let (mut code, expires): (String, u32) = pa.call("OpenPairingCode", &()).await.unwrap();
    assert!(expires > 0 && expires <= 120);
    let mut codes = vec![code.clone()];
    let mut updates = Vec::new();
    for n in 1..=3 {
        assert_eq!(code.len(), 9);
        let wrong = if code == "0000 0000" {
            "00000001"
        } else {
            "00000000"
        };
        // The last attempt may not be over yet on its side.
        while let Err(e) = pb.call::<_, _, u64>("PairFromCode", &(&to, wrong)).await {
            assert!(error_name(&e).ends_with(".PairingBusy"), "{e}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let end = if n < 3 {
            "PairingCode"
        } else {
            "window-closed"
        };
        loop {
            let m = tokio::time::timeout(WAIT, owner.next())
                .await
                .expect(end)
                .unwrap()
                .unwrap();
            let member = m.header().member().unwrap().to_string();
            if member == "PairingCode" {
                let (c, _): (String, u32) = m.body().deserialize().unwrap();
                assert_ne!(c, code);
                codes.push(c.clone());
                code = c;
            } else if member == "PairingUpdate" {
                let d: PairingDto = m.body().deserialize().unwrap();
                updates.push(d.event);
            }
            // `window-closed` also ends the window with the link, before the first code.
            if member == end || n == 3 && updates.last().is_some_and(|e| e == end) {
                break;
            }
        }
    }
    assert!(updates.contains(&"code-renewed".to_owned()), "{updates:?}");
    let e = pa
        .call::<_, _, (String, u32)>("OpenPairingCode", &())
        .await
        .unwrap_err();
    assert_eq!(
        error_name(&e),
        "io.github.mrgryzon.Nibble.Error.PairingLocked"
    );
    let _: (String, u32) = pa.call("OpenPairingWindow", &()).await.unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut seen = 0;
    while let Some(Some(Ok(m))) = other.next().now_or_never() {
        seen += 1;
        assert_ne!(m.header().member().unwrap().as_str(), "PairingCode");
        for c in &codes {
            assert!(!contains(m.data().bytes(), c.as_bytes()), "a code leaked");
        }
    }
    assert!(seen > 0);
    a.run.shutdown().await;
    b.run.shutdown().await;
}

fn names(v: &[(String, Vec<u8>)]) -> Vec<&str> {
    v.iter().map(|(n, _)| n.as_str()).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// "Where to sync": the choice, the list, the `Silent` property, and that both survive a
/// restart. The network is the test's own: nothing is read from the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn where_to_sync_over_dbus() {
    let Some(bus) = Bus::start() else { return };
    let dir = tempfile::tempdir().unwrap();
    let here = Arc::new(Mutex::new("wifi:6161"));
    let source = {
        let here = here.clone();
        NetworkSource(Arc::new(move || {
            vec![Network {
                id: (*here.lock().unwrap()).into(),
                name: "Example".into(),
                interface: "test0".into(),
            }]
        }))
    };
    let options = Options {
        networks: source,
        ..opts(dir.path(), "a", &bus)
    };
    let fake = Counting::new(FakeBackend::new());
    let run = daemon::start(options.clone(), Some(SeqConnector::one(&fake)))
        .await
        .expect("daemon starts");
    let (_c, p) = client(&bus).await;
    let silent = async |want: &str| {
        let deadline = tokio::time::Instant::now() + WAIT;
        while p.get_property::<String>("Silent").await.unwrap() != want {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Silent is not {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let set = async |on: &str| {
        let change = HashMap::from([("SyncOn", Variant::from(on))]);
        let () = p.call("SetSettings", &(change,)).await.unwrap();
    };
    let networks = async || -> Vec<NetworkDto> { p.call("Networks", &()).await.unwrap() };

    let s: SettingsDto = p.call("GetSettings", &()).await.unwrap();
    assert_eq!(s.sync_on, "every");
    silent("").await;

    set("chosen").await;
    silent("network-not-chosen").await;
    assert_eq!(p.get_property::<String>("Status").await.unwrap(), "running");
    assert_eq!(p.get_property::<u16>("ListeningPort").await.unwrap(), 0);
    let addrs: Vec<String> = p.get_property("ListeningAddresses").await.unwrap();
    assert!(addrs.is_empty());
    let d: DiagnosticsDto = p.call("Diagnostics", &()).await.unwrap();
    assert_eq!(d.silent, "network-not-chosen");
    assert!(!format!("{d:?}").contains("Example"), "no network names");

    let l = networks().await;
    assert_eq!(l.len(), 1);
    assert_eq!(
        (l[0].id.as_str(), l[0].name.as_str()),
        ("wifi:6161", "Example")
    );
    assert!(l[0].current && !l[0].chosen);
    let e = p
        .call::<_, _, ()>("AddNetwork", &("wifi:00",))
        .await
        .unwrap_err();
    assert!(error_name(&e).ends_with("InvalidArgument"), "{e:?}");
    let () = p.call("AddNetwork", &("wifi:6161",)).await.unwrap();
    silent("").await;
    assert!(p.get_property::<u16>("ListeningPort").await.unwrap() > 0);
    assert!(networks().await[0].chosen);

    // Another network: noticed without a netlink event.
    *here.lock().unwrap() = "wifi:6262";
    silent("network-not-chosen").await;
    let l = networks().await;
    assert_eq!(l.len(), 2, "{l:?}");
    assert!(l[0].current && !l[0].chosen);
    assert!(!l[1].current && l[1].chosen);
    *here.lock().unwrap() = "wifi:6161";
    silent("").await;
    *here.lock().unwrap() = "wifi:6262";
    silent("network-not-chosen").await;

    // Kept over a restart; a silent daemon starts.
    run.shutdown().await;
    let run = daemon::start(options, Some(SeqConnector::one(&fake)))
        .await
        .expect("a silent daemon starts");
    let (_c2, p2) = client(&bus).await;
    assert_eq!(
        p2.get_property::<String>("Silent").await.unwrap(),
        "network-not-chosen"
    );
    let s: SettingsDto = p2.call("GetSettings", &()).await.unwrap();
    assert_eq!(s.sync_on, "chosen");

    let () = p2.call("RemoveNetwork", &("wifi:6161",)).await.unwrap();
    let e = p2
        .call::<_, _, ()>("RemoveNetwork", &("wifi:6161",))
        .await
        .unwrap_err();
    assert!(error_name(&e).ends_with("InvalidArgument"), "{e:?}");
    let bad = HashMap::from([("SyncOn", Variant::from("sometimes"))]);
    let e = p2
        .call::<_, _, ()>("SetSettings", &(bad,))
        .await
        .unwrap_err();
    assert!(error_name(&e).ends_with("InvalidSetting"), "{e:?}");
    let change = HashMap::from([("SyncOn", Variant::from("found"))]);
    let () = p2.call("SetSettings", &(change,)).await.unwrap();
    assert!(
        until(WAIT, || run.daemon.silent_reason() == "waiting-for-device").await,
        "waits"
    );
    let change = HashMap::from([("SyncOn", Variant::from("every"))]);
    let () = p2.call("SetSettings", &(change,)).await.unwrap();
    assert!(until(WAIT, || run.daemon.listening_port() > 0).await);
    assert_eq!(run.daemon.silent_reason(), "");
    run.shutdown().await;
}

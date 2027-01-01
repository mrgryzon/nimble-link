// SPDX-License-Identifier: GPL-3.0-or-later
//! Endpoint: one socket that listens and dials, per-install port, specific bind and rebind,
//! bind hook (03 §3.1).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::*;
use nibble_transport::{BindAddr, BindConfig, BindHook, TransportEvent};

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn dials_and_listens_on_one_socket() {
    let (mut a, mut b) = session_pair_infos().await;
    // The dialer's source address is its listening address (03 §3.1).
    let (ia, ib) = (&a.1, &b.1);
    assert_ne!(ia.we_dialed, ib.we_dialed);
    assert_eq!(ia.remote, b.0.addr());
    assert_eq!(ib.remote, a.0.addr());
    assert_eq!(ia.peer, b.0.device());
    assert_eq!(ib.peer, a.0.device());
    assert_eq!(ia.effective_minor, 0);
    assert!(ia.caps.contains("clip.text") && ia.caps.pull());
    // Works the other way round too: both sides can reach each other on that socket.
    a.0.t.ping(b.0.device(), WAIT).await.unwrap();
    b.0.t.ping(a.0.device(), WAIT).await.unwrap();
    let _ = (&mut a, &mut b);
}

async fn session_pair_infos() -> (
    (Node, nibble_transport::SessionInfo),
    (Node, nibble_transport::SessionInfo),
) {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let mut b = Node::start(test_config(LOOPBACK4)).await;
    link(&a, &b);
    let ia = a.session_up(WAIT).await;
    let ib = b.session_up(WAIT).await;
    ((a, ia), (b, ib))
}

#[tokio::test]
async fn ipv6_loopback_session() {
    let mut a = Node::start(test_config("::1")).await;
    let mut b = Node::start(test_config("::1")).await;
    link(&a, &b);
    let ia = a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    assert!(ia.remote.is_ipv6());
}

#[tokio::test]
async fn dual_stack_wildcard_accepts_ipv4() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind = BindConfig::default(); // [::] dual-stack
    let mut a = Node::start(cfg).await;
    assert!(a.addr().ip().is_unspecified());
    let mut b = Node::start(test_config(LOOPBACK4)).await;
    a.trust(&b);
    b.trust(&a);
    let a_addr = std::net::SocketAddr::new("127.0.0.1".parse().unwrap(), a.addr().port());
    b.t.set_addresses(a.device(), vec![a_addr], false);
    a.t.set_addresses(b.device(), vec![b.addr()], false);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
}

#[tokio::test]
async fn per_install_port_with_ephemeral_fallback() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let port = a.addr().port();
    // Port taken by `a`: `b` falls back and reports it.
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind.port = port;
    let b = Node::start(cfg.clone()).await;
    assert!(!b.t.bound().preferred_port);
    assert_ne!(b.addr().port(), port);
    a.t.shutdown().await;
    drop(a);
    // Free again: the persisted port is used.
    let mut c = None;
    for _ in 0..50 {
        let n = Node::start(cfg.clone()).await;
        if n.t.bound().preferred_port {
            c = Some(n);
            break;
        }
        n.t.shutdown().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let c = c.expect("persisted port reused");
    assert_eq!(c.addr().port(), port);
}

#[tokio::test]
async fn bind_hook_runs_on_start_and_rebind() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = calls.clone();
    let hook: BindHook = Arc::new(move |_s| {
        c2.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind_hook = Some(hook);
    let a = Node::start(cfg).await;
    // UDP and the TCP listener on the same port.
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(a.t.bound().tcp);
    a.t.rebind(BindConfig {
        addr: BindAddr::Specific("127.0.0.1".parse().unwrap()),
        port: 0,
    })
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    // A failing hook aborts the start: no unhooked socket is ever used.
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind_hook = Some(Arc::new(|_s| Err(std::io::Error::other("no wifi"))));
    let r = nibble_transport::Transport::start(
        cfg,
        Arc::new(nibble_crypto::Identity::generate()),
        nibble_crypto::SharedPins::new([]),
    )
    .await;
    assert!(r.is_err());
}

#[tokio::test]
async fn specific_address_rebind() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let mut b = Node::start(test_config(LOOPBACK4)).await;
    let old = a.addr();
    // Rebind to another specific address (the Wi-Fi address changed).
    let bound =
        a.t.rebind(BindConfig {
            addr: BindAddr::Specific("127.0.0.2".parse().unwrap()),
            port: 0,
        })
        .unwrap();
    assert_eq!(bound.local.ip().to_string(), "127.0.0.2");
    assert_eq!(a.addr(), bound.local);
    assert_ne!(a.addr(), old);
    // The old address no longer answers; the new one does.
    link(&a, &b);
    a.session_up(WAIT).await;
    let info = b.session_up(WAIT).await;
    assert_eq!(info.remote, bound.local);
    b.quiet(Duration::from_millis(200), |e| {
        matches!(e, TransportEvent::SessionDown { .. })
    })
    .await;
}

/// A connection that is still being made keeps quinn's endpoint alive for seconds after a close.
/// The port must be free all the same: "silent" means closed (03 §3.4a), and the next start wants
/// the same port.
#[tokio::test]
async fn the_port_is_free_after_shutdown_during_a_dial() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    // Takes the packets and never answers.
    let deaf = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = deaf.local_addr().unwrap();
    let pk = nibble_crypto::Identity::generate().public_key();
    let t = a.t.clone();
    let dial = tokio::spawn(async move { t.dial_pairing(pk, &[addr]).await.map(drop) });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let port = a.addr();
    a.t.shutdown().await;
    std::net::UdpSocket::bind(port).expect("the UDP port is free");
    dial.abort();
}

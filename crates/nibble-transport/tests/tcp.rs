// SPDX-License-Identifier: GPL-3.0-or-later
//! QUIC inside TCP (03 §3.9): when it is used, how it ends, and what a hostile device on the LAN
//! can do with the open port.

mod common;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use nibble_crypto::Identity;
use nibble_transport::tcp::{MAX_LINKS, frame::MAX_PACKET};
use nibble_transport::{
    BindAddr, BindConfig, CloseCode, PairClose, PairDialError, SessionEnd, TransportEvent, Via,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(5);

/// Read until the other side closes; what came before.
async fn read_to_close(s: &mut TcpStream) -> Vec<u8> {
    let mut got = Vec::new();
    let _ = timeout(WAIT, s.read_to_end(&mut got))
        .await
        .expect("closed");
    got
}

async fn session_down(n: &mut Node) -> SessionEnd {
    n.expect(WAIT, |e| match e {
        TransportEvent::SessionDown { reason, .. } => Some(*reason),
        _ => None,
    })
    .await
}

/// Wait until `n` holds no TCP connection and no pre-auth place.
async fn idle(n: &Node) {
    timeout(WAIT, async {
        while n.t.stats().tcp_open > 0 || n.t.stats().inbound_inflight > 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("everything released");
}

#[tokio::test]
async fn no_tcp_connection_while_udp_works() {
    let (a, b) = session_pair().await;
    // Past the time at which TCP would have been tried.
    sleep(Duration::from_millis(600)).await;
    for n in [&a, &b] {
        let s = n.t.stats();
        assert_eq!((s.tcp_dialed, s.tcp_accepted, s.tcp_refused), (0, 0, 0));
    }
}

/// UDP blocked both ways, and only towards one of the two: the session comes up over TCP, and each
/// side reports it.
#[tokio::test]
async fn blocked_udp_falls_back_to_tcp() {
    for (block_a, block_b) in [(true, true), (true, false), (false, true)] {
        let cfg = |block| {
            let cfg = test_config(LOOPBACK4);
            if block { without_udp(cfg) } else { cfg }
        };
        let mut a = Node::start(cfg(block_a)).await;
        let mut b = Node::start(cfg(block_b)).await;
        link(&a, &b);
        let (ia, ib) = (a.session_up(WAIT).await, b.session_up(WAIT).await);
        assert_eq!((ia.via, ib.via), (Via::Tcp, Via::Tcp));
        assert_ne!(ia.we_dialed, ib.we_dialed);
        let (dialer, listener, target) = if ia.we_dialed {
            (&ia, &ib, b.addr())
        } else {
            (&ib, &ia, a.addr())
        };
        assert_eq!(dialer.remote, target);
        assert!(dialer.dialable());
        // The other end is a port nobody listens on: it must not be stored.
        assert!(!listener.dialable());
        assert!(![a.addr(), b.addr()].contains(&listener.remote));
        a.t.ping(b.device(), WAIT).await.unwrap();
        b.t.ping(a.device(), WAIT).await.unwrap();
    }
}

/// UDP gets to the listener but its answers do not come back. The handshakes that hang there use up
/// the places of this source; TCP gets one of them.
#[tokio::test]
async fn half_open_udp_handshakes_do_not_keep_tcp_out() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind = BindConfig::default();
    cfg.timeouts.handshake = Duration::from_secs(10);
    let mut b = Node::start(cfg).await;
    let mut cfg = without_udp(test_config(LOOPBACK4));
    cfg.dial.hi_grace_ms = 60_000;
    let mut a = Node::start(cfg).await;
    a.trust(&b);
    b.trust(&a);
    // Two addresses of the same listener: two handshakes from one source.
    let port = b.addr().port();
    let addrs = ["127.0.0.1", "127.0.0.5"].map(|ip| SocketAddr::new(ip.parse().unwrap(), port));
    a.t.skip_grace_once(b.device());
    a.t.set_addresses(b.device(), addrs.to_vec(), false);
    a.t.skip_grace_once(b.device());
    assert_eq!(a.session_up(WAIT).await.via, Via::Tcp);
    b.session_up(WAIT).await;
}

#[tokio::test]
async fn pairing_dial_falls_back_to_tcp() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let b = Node::start(without_udp(test_config(LOOPBACK4))).await;
    let mut window = b.t.open_pairing_window().await;
    let i = a.t.dial_pairing(b.pk(), &[b.addr()]).await.expect("dialed");
    let r = timeout(WAIT, window.accept()).await.unwrap().unwrap();
    assert_eq!((i.via(), r.via()), (Via::Tcp, Via::Tcp));
    assert!(i.channel_binding() == r.channel_binding());
    assert_eq!(i.remote_address(), b.addr());
    r.close(PairClose::Paired);
    assert_eq!(
        timeout(WAIT, i.closed()).await.unwrap(),
        Some(CloseCode::Paired)
    );
    // Dropping the connections ends the TCP connection.
    drop((i, r));
    idle(&a).await;
    idle(&b).await;
    // Without a window the handshake fails over TCP as it does over UDP.
    drop(window);
    sleep(Duration::from_millis(50)).await;
    let r = a.t.dial_pairing(b.pk(), &[b.addr()]).await;
    assert!(matches!(r, Err(PairDialError::Failed)), "{r:?}");
}

/// Close codes arrive although the TCP connection ends right after them.
#[tokio::test]
async fn close_codes_arrive_and_the_connection_ends() {
    let mut a = Node::start(without_udp(test_config(LOOPBACK4))).await;
    let mut b = Node::start(without_udp(test_config(LOOPBACK4))).await;
    link(&a, &b);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    a.t.unpair(b.device()).await;
    let end = session_down(&mut b).await;
    assert!(
        matches!(
            end,
            SessionEnd::PeerClosed(CloseCode::Unpaired) | SessionEnd::ControlStreamEnded
        ),
        "{end:?}"
    );
    b.t.remove_peer(a.device(), CloseCode::NoError);
    idle(&a).await;
    idle(&b).await;
}

/// A killed peer is noticed at once: the system ends its TCP connection.
#[tokio::test]
async fn a_broken_tcp_connection_ends_the_session() {
    let mut n = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    n.pins.insert(id.public_key());
    n.t.set_peer(id.public_key(), None);
    let raw = Raw::tcp(id);
    let s = RawSession::open(&raw, &n.pk(), n.addr()).await;
    assert_eq!(n.session_up(WAIT).await.via, Via::Tcp);
    let start = Instant::now();
    raw.kill();
    assert_eq!(session_down(&mut n).await, SessionEnd::Error);
    assert!(start.elapsed() < Duration::from_secs(2));
    idle(&n).await;
    drop(s);
}

#[tokio::test]
async fn a_rebind_moves_the_listener_and_ends_tcp_sessions() {
    let mut a = Node::start(without_udp(test_config(LOOPBACK4))).await;
    let mut b = Node::start(without_udp(test_config(LOOPBACK4))).await;
    link(&a, &b);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    let old = a.addr();
    let bound =
        a.t.rebind(BindConfig {
            addr: BindAddr::Specific("127.0.0.2".parse().unwrap()),
            port: old.port(),
        })
        .unwrap();
    assert!(bound.tcp);
    b.t.set_addresses(a.device(), vec![bound.local], true);
    session_down(&mut a).await;
    session_down(&mut b).await;
    a.session_up(WAIT).await;
    let info = b.session_up(WAIT).await;
    assert_eq!(info.remote.ip(), bound.local.ip());
    assert!(TcpStream::connect(old).await.is_err(), "old listener gone");
}

/// Only the TCP port is taken: UDP works on it, and nothing listens for TCP.
#[tokio::test]
async fn a_taken_tcp_port_leaves_udp_working() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind.port = taken.local_addr().unwrap().port();
    let mut a = Node::start(cfg).await;
    let bound = a.t.bound();
    assert!(bound.preferred_port && !bound.tcp);
    let mut b = Node::start(test_config(LOOPBACK4)).await;
    link(&a, &b);
    assert_eq!(a.session_up(WAIT).await.via, Via::Udp);
    b.session_up(WAIT).await;
}

/// A device that syncs only on the interfaces with these addresses, which can be changed.
async fn restricted(port: u16, ips: &[&str]) -> (Node, impl Fn(&[&str])) {
    let parse = |ips: &[&str]| -> Vec<(IpAddr, u8)> {
        ips.iter().map(|ip| (ip.parse().unwrap(), 32)).collect()
    };
    let list = Arc::new(Mutex::new(parse(ips)));
    let mut cfg = test_config(LOOPBACK4);
    cfg.bind = BindConfig {
        addr: BindAddr::Wildcard,
        port,
    };
    cfg.only_on_link = true;
    let l = list.clone();
    cfg.interfaces = Some(Arc::new(move || Some(l.lock().unwrap().clone())));
    let n = Node::start(cfg).await;
    (n, move |ips: &[&str]| *list.lock().unwrap() = parse(ips))
}

async fn reachable(ip: &str, port: u16) -> bool {
    let to = SocketAddr::new(ip.parse().unwrap(), port);
    TcpStream::connect(to).await.is_ok()
}

/// Wait until the TCP port is open on `open` and closed on `closed`.
async fn ports(port: u16, open: &[&str], closed: &[&str]) {
    timeout(WAIT, async {
        loop {
            let mut ok = true;
            for ip in open {
                ok &= reachable(ip, port).await;
            }
            for ip in closed {
                ok &= !reachable(ip, port).await;
            }
            if ok {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the right ports are open");
}

/// SR4-02: on networks that were not chosen, nothing shows that a device listens. The listeners
/// follow the addresses of the chosen ones.
#[tokio::test]
async fn tcp_listens_on_the_chosen_addresses_only() {
    let (mut a, set) = restricted(0, &["127.0.0.2"]).await;
    let bound = a.t.bound();
    assert!(bound.local.ip().is_unspecified() && bound.tcp);
    let port = bound.local.port();
    assert!(reachable("127.0.0.2", port).await);
    assert!(!reachable("127.0.0.1", port).await);

    let v6 = bound.local.is_ipv6() && TcpListener::bind("[::1]:0").await.is_ok();
    let now: &[&str] = if v6 {
        &["127.0.0.3", "::1"]
    } else {
        &["127.0.0.3"]
    };
    set(now);
    a.t.network_changed();
    ports(port, now, &["127.0.0.1", "127.0.0.2"]).await;
    assert_eq!(a.t.bound(), bound, "the same port, and UDP is untouched");

    // A session over TCP arrives there, and goes out from here.
    idle(&a).await;
    let mut b = Node::start(without_udp(test_config(LOOPBACK4))).await;
    a.trust(&b);
    b.trust(&a);
    let to = SocketAddr::new("127.0.0.3".parse().unwrap(), port);
    b.t.set_addresses(a.device(), vec![to], false);
    b.t.skip_grace_once(a.device());
    assert_eq!(b.session_up(WAIT).await.via, Via::Tcp);
    a.session_up(WAIT).await;
    a.t.shutdown().await;
    ports(port, &[], now).await;
}

#[tokio::test]
async fn a_restricted_device_dials_over_tcp() {
    let (mut a, _) = restricted(0, &["127.0.0.2"]).await;
    let mut b = Node::start(without_udp(test_config(LOOPBACK4))).await;
    a.trust(&b);
    b.trust(&a);
    a.t.set_addresses(b.device(), vec![b.addr()], false);
    a.t.skip_grace_once(b.device());
    let up = a.session_up(WAIT).await;
    assert!(up.via == Via::Tcp && up.we_dialed);
    b.session_up(WAIT).await;
}

/// An address that is not there or whose port is taken does not stop the others, nor change the
/// install's port, and is tried again.
#[tokio::test]
async fn an_address_that_cannot_be_bound_leaves_the_others() {
    let taken = TcpListener::bind("127.0.0.3:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let (a, set) = restricted(port, &["192.0.2.1", "127.0.0.3", "127.0.0.2"]).await;
    let bound = a.t.bound();
    assert!(bound.preferred_port && bound.tcp);
    ports(port, &["127.0.0.2"], &["127.0.0.1"]).await;
    drop(taken);
    a.t.network_changed();
    ports(port, &["127.0.0.2", "127.0.0.3"], &["127.0.0.1"]).await;
    set(&["192.0.2.1"]);
    a.t.network_changed();
    ports(port, &[], &["127.0.0.2", "127.0.0.3"]).await;
    assert!(!a.t.bound().tcp);
}

/// UDP stops in the middle of a session. Nothing says so: the session ends at the idle timeout, and
/// the next one is on TCP.
#[tokio::test]
async fn udp_blocked_during_a_session() {
    let blocked = Arc::new(AtomicBool::new(false));
    let cfg = || {
        let mut cfg = test_config(LOOPBACK4);
        let blocked = blocked.clone();
        cfg.datagram_filter = Some(Arc::new(move |_| !blocked.load(Ordering::Relaxed)));
        cfg.timeouts.idle = Duration::from_secs(2);
        cfg.keep_alive = Duration::from_millis(500);
        cfg
    };
    let mut a = Node::start(cfg()).await;
    let mut b = Node::start(cfg()).await;
    link(&a, &b);
    assert_eq!(a.session_up(WAIT).await.via, Via::Udp);
    b.session_up(WAIT).await;
    blocked.store(true, Ordering::Relaxed);
    assert_eq!(session_down(&mut a).await, SessionEnd::TimedOut);
    assert_eq!(a.session_up(WAIT).await.via, Via::Tcp);
    assert_eq!(b.session_up(WAIT).await.via, Via::Tcp);
}

/// The same with the timings of the app; prints how long it takes.
#[tokio::test]
#[ignore = "takes more than 5 minutes"]
#[allow(clippy::print_stdout)]
async fn udp_blocked_during_a_session_with_real_timings() {
    let blocked = Arc::new(AtomicBool::new(false));
    let cfg = || {
        let blocked = blocked.clone();
        nibble_transport::TransportConfig {
            bind: test_config(LOOPBACK4).bind,
            datagram_filter: Some(Arc::new(move |_| !blocked.load(Ordering::Relaxed))),
            ..Default::default()
        }
    };
    let mut a = Node::start(cfg()).await;
    let mut b = Node::start(cfg()).await;
    link(&a, &b);
    a.session_up(WAIT).await;
    b.session_up(WAIT).await;
    let start = Instant::now();
    blocked.store(true, Ordering::Relaxed);
    let long = Duration::from_secs(400);
    for n in [&mut a, &mut b] {
        let info = n.session_up(long).await;
        assert_eq!(info.via, Via::Tcp);
        println!("back over TCP after {:?}", start.elapsed());
    }
}

// ---------------------------------------------------------------------------------------
// Hostile devices.

/// Sources outside the local network are closed at once, without a byte.
#[tokio::test]
async fn non_local_sources_get_nothing() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.tcp_filter = Some(Arc::new(|src| !src.ip().is_loopback()));
    let a = Node::start(cfg).await;
    let mut s = TcpStream::connect(a.addr()).await.unwrap();
    assert!(read_to_close(&mut s).await.is_empty());
    let st = a.t.stats();
    assert_eq!((st.tcp_accepted, st.tcp_refused), (0, 1));
}

/// Bad lengths end the connection at once; garbage with good lengths, a byte now and then, and
/// silence end at the deadline. Nothing is ever answered to them with more than QUIC would.
#[tokio::test]
async fn garbage_and_slow_connections_end() {
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_millis(800);
    cfg.preauth.source_burst = 100;
    let a = Node::start(cfg).await;
    for bad in [
        [0u8, 0],
        (MAX_PACKET as u16 + 1).to_be_bytes(),
        [0xff, 0xff],
    ] {
        let start = Instant::now();
        let mut s = TcpStream::connect(a.addr()).await.unwrap();
        s.write_all(&bad).await.unwrap();
        assert!(read_to_close(&mut s).await.is_empty());
        assert!(start.elapsed() < Duration::from_millis(500), "at once");
        idle(&a).await;
    }
    assert_eq!(a.t.stats().handshake_timeouts, 0);

    // Silent.
    let start = Instant::now();
    let mut s = TcpStream::connect(a.addr()).await.unwrap();
    assert!(read_to_close(&mut s).await.is_empty());
    assert!(start.elapsed() >= Duration::from_millis(700));
    // One byte at a time, of a packet that never gets complete.
    let start = Instant::now();
    let mut s = TcpStream::connect(a.addr()).await.unwrap();
    s.write_all(&[0x10, 0]).await.unwrap();
    while s.write_all(b"x").await.is_ok() {
        assert!(start.elapsed() < Duration::from_secs(3), "never closed");
        sleep(Duration::from_millis(100)).await;
    }
    assert!(start.elapsed() >= Duration::from_millis(700));
    // Packets that are no QUIC.
    let start = Instant::now();
    let mut s = TcpStream::connect(a.addr()).await.unwrap();
    while s.write_all(&[0, 40]).await.is_ok() && s.write_all(&[0x41; 40]).await.is_ok() {
        assert!(start.elapsed() < Duration::from_secs(3), "never closed");
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(a.t.stats().handshake_timeouts, 3);
    idle(&a).await;
}

/// 1000 connections of one source: a few places, a small bucket, and UDP and other sources go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_of_connections_keeps_nobody_out() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let flood = {
        let addr = a.addr();
        tokio::spawn(async move {
            let mut held = Vec::new();
            for _ in 0..1000 {
                let s = tokio::net::TcpSocket::new_v4().unwrap();
                s.bind("127.0.0.9:0".parse().unwrap()).unwrap();
                held.push(s.connect(addr).await);
            }
            held
        })
    };
    while a.t.stats().tcp_refused == 0 {
        sleep(Duration::from_millis(1)).await;
    }
    for (via, name) in [(Via::Udp, "udp"), (Via::Tcp, "tcp")] {
        let id = Identity::generate();
        a.pins.insert(id.public_key());
        a.t.set_peer(id.public_key(), None);
        let raw = Raw::over(via, id);
        let s = RawSession::open(&raw, &a.pk(), a.addr()).await;
        assert_eq!(a.session_up(WAIT).await.via, via, "{name}");
        drop(s);
    }
    let held = flood.await.unwrap();
    let st = a.t.stats();
    // The burst of 8 and what the bucket refills meanwhile.
    assert!(st.tcp_accepted <= 12, "{st:?}");
    assert!(
        st.tcp_open <= MAX_LINKS && st.inbound_inflight <= 2,
        "{st:?}"
    );
    drop(held);
    idle_except(&a, 1).await;
}

/// Wait until only `left` TCP connections are open.
async fn idle_except(n: &Node, left: usize) {
    timeout(WAIT, async {
        while n.t.stats().tcp_open > left {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closed");
}

/// One TCP connection carries one QUIC connection: a second one ends both. Each would otherwise
/// get around the limits on handshakes.
#[tokio::test]
async fn a_second_quic_connection_on_one_tcp_connection_ends_it() {
    let mut a = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    a.pins.insert(id.public_key());
    a.t.set_peer(id.public_key(), None);
    let raw = Raw::tcp(id);
    let (first, _carrier, link) = raw.connect_owned(&a.pk(), a.addr()).await;
    let second = timeout(WAIT, raw.again_on(&link, &a.pk())).await;
    assert!(second.expect("ended").is_err());
    timeout(WAIT, link.broken()).await.expect("closed");
    drop(first);
    idle(&a).await;
    a.quiet(Duration::from_millis(100), |e| {
        matches!(e, TransportEvent::SessionUp(_))
    })
    .await;
}

/// A server cannot start a QUIC connection on a TCP connection that we dialed.
#[tokio::test]
async fn the_dialed_side_cannot_start_a_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let a = Node::start(test_config(LOOPBACK4)).await;
    let t = a.t.clone();
    let dial = tokio::spawn(async move {
        let pk = Identity::generate().public_key();
        t.dial_pairing(pk, &[addr]).await
    });
    let (stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let raw = Raw::tcp(Identity::generate());
    let link = raw.adopt(stream, addr);
    let r = timeout(WAIT, raw.again_on(&link, &a.pk())).await.unwrap();
    assert!(r.is_err());
    assert!(dial.await.unwrap().is_err());
    assert!(a.t.stats().dropped_attempts >= 1);
    idle(&a).await;
}

/// The TCP connection of a stalled dial ends with the dial.
#[tokio::test]
async fn a_silent_server_is_given_up_at_the_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = test_config(LOOPBACK4);
    cfg.timeouts.handshake = Duration::from_millis(500);
    let a = Node::start(cfg).await;
    let start = Instant::now();
    let r =
        a.t.dial_pairing(Identity::generate().public_key(), &[addr])
            .await;
    assert!(matches!(r, Err(PairDialError::Failed)), "{r:?}");
    assert!(start.elapsed() >= Duration::from_millis(790));
    assert!(start.elapsed() < Duration::from_secs(2));
    let (mut s, _) = listener.accept().await.unwrap();
    assert!(
        !read_to_close(&mut s).await.is_empty(),
        "an Initial was sent"
    );
    idle(&a).await;
}

/// `Carrier` must not keep a QUIC connection open that nobody uses any more.
#[tokio::test]
async fn dropping_a_connection_closes_it() {
    let a = Node::start(test_config(LOOPBACK4)).await;
    let id = Identity::generate();
    a.pins.insert(id.public_key());
    a.t.set_peer(id.public_key(), None);
    let raw = Raw::tcp(id);
    let (conn, carrier, _) = raw.connect_owned(&a.pk(), a.addr()).await;
    drop((conn, carrier));
    idle(&a).await;
}

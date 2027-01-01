// SPDX-License-Identifier: GPL-3.0-or-later
//! Devices on networks that block UDP pair, sync and reconnect over TCP (03 §3.9). The transport
//! tests (`nibble-transport/tests/tcp.rs`) have the details and the hostile cases.

use nibble_core::{CoreConfig, DeviceKind, SessionDiag, Via};
use nibble_testkit::harness::{Net, Peer, pair, without_udp};
use nibble_transport::dial::DialTiming;

const PC_PHONE: [DeviceKind; 2] = [DeviceKind::Desktop, DeviceKind::Phone];

/// The delay of the app before TCP is tried. quinn repeats a lost first packet after 1 s, so with the
/// short delay of the harness TCP would win against a peer that is just restarting.
fn real_delay(mut cfg: CoreConfig) -> CoreConfig {
    cfg.transport.dial.tcp_delay_ms = DialTiming::default().tcp_delay_ms;
    cfg
}

fn session(p: &Peer, with: &Peer) -> SessionDiag {
    let sessions = p.core().diagnostics().sessions;
    let s = sessions.into_iter().find(|s| s.peer == with.id());
    s.expect("a session")
}

fn sync_both_ways(a: &Peer, b: &Peer, tag: &str) {
    for (from, to) in [(a, b), (b, a)] {
        let text = format!("{tag} from {}", from.name);
        from.copy(&text);
        to.wait_clipboard(&text);
    }
}

/// Pairing, text and reconnecting after either side restarts, with the lower device ID in each of the
/// two roles: only the device that scanned the code knows an address, so it dials, also with the
/// higher ID.
#[test]
fn pair_sync_and_reconnect_without_udp() {
    let mut seen = [false; 2];
    for round in 0.. {
        let mut net = Net::with(&PC_PHONE, |_, cfg| without_udp(cfg));
        let dialer_is_lo = net.peers[1].id().as_bytes() < net.peers[0].id().as_bytes();
        if std::mem::replace(&mut seen[usize::from(dialer_is_lo)], true) {
            assert!(round < 60, "IDs are random");
            continue;
        }
        let tag = format!("dialer is lo: {dialer_is_lo}");
        pair(&net.peers[0], &net.peers[1]);
        sync_both_ways(&net.peers[0], &net.peers[1], &tag);
        for victim in [0, 1] {
            net.peers[victim].restart();
            let (r, i) = (&net.peers[0], &net.peers[1]);
            r.wait_connected(i.id());
            i.wait_connected(r.id());
            let (sr, si) = (session(r, i), session(i, r));
            assert_eq!((sr.via, si.via), (Via::Tcp, Via::Tcp), "{tag}");
            assert_eq!((sr.we_dialed, si.we_dialed), (false, true), "{tag}");
            assert_eq!(si.remote, r.addr(), "{tag}");
            sync_both_ways(r, i, &format!("{tag}, restarted {victim}"));
        }
        if seen == [true; 2] {
            return;
        }
    }
}

/// Three devices, one of them behind a network without UDP: it uses TCP with both others, and they
/// use UDP with each other and never dial TCP between them.
#[test]
fn one_of_three_without_udp() {
    let net = Net::with(&[DeviceKind::Desktop; 3], |i, cfg| {
        if i == 2 {
            without_udp(cfg)
        } else {
            real_delay(cfg)
        }
    });
    let [a, b, c] = &net.peers[..] else {
        unreachable!()
    };
    pair(a, b);
    let t = b.core().diagnostics().transport;
    assert_eq!((t.tcp_dialed, t.tcp_accepted), (0, 0));
    pair(a, c);
    pair(b, c);
    assert_eq!(session(a, b).via, Via::Udp);
    assert_eq!(session(c, a).via, Via::Tcp);
    assert_eq!(session(c, b).via, Via::Tcp);
    for p in &net.peers {
        let text = format!("to all from {}", p.name);
        p.copy(&text);
        for q in net.peers.iter().filter(|q| q.id() != p.id()) {
            q.wait_clipboard(&text);
        }
    }
}

/// While UDP works nobody makes a TCP connection: not for pairing, and not after a restart.
#[test]
fn no_tcp_connection_while_udp_works() {
    let mut net = Net::with(&PC_PHONE, |_, cfg| real_delay(cfg));
    pair(&net.peers[0], &net.peers[1]);
    net.peers[1].restart();
    let (a, b) = (&net.peers[0], &net.peers[1]);
    a.wait_connected(b.id());
    b.wait_connected(a.id());
    sync_both_ways(a, b, "udp");
    for p in [a, b] {
        let d = p.core().diagnostics();
        assert!(d.tcp_listening);
        assert_eq!(d.sessions[0].via, Via::Udp);
        assert_eq!((d.transport.tcp_dialed, d.transport.tcp_accepted), (0, 0));
    }
}

/// Another program has the TCP port: the core says so and works over UDP.
#[test]
fn a_taken_tcp_port_is_reported() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let net = Net::with(&PC_PHONE, |i, mut cfg| {
        if i == 0 {
            cfg.port = Some(port);
        }
        cfg
    });
    let (a, b) = (&net.peers[0], &net.peers[1]);
    let d = a.core().diagnostics();
    assert_eq!(d.local_addr.unwrap().port(), port);
    assert!(!d.tcp_listening);
    assert!(d.last_errors.iter().any(|e| e.contains("TCP port")));
    pair(a, b);
    sync_both_ways(a, b, "udp only");
}

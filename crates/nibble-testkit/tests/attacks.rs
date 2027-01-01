// SPDX-License-Identifier: GPL-3.0-or-later
//! Malicious-peer scripts at the core level, for the security review (SR2).
//!
//! A victim core `V` is paired with an honest peer `H` and with a device `M` whose key `V` has
//! pinned. `M` is stopped and its stored identity is used by a scripted QUIC client
//! (`nibble_testkit::raw`) that breaks the protocol in one specific way. Each test checks the
//! exact close or reset code (spec 03 §3.8, 07 §7.2–7.4) **and** that `V` keeps its session with
//! `H` and keeps syncing with it. Transport-level versions of the same scripts, without a core
//! around, are in `crates/nibble-transport/tests/{session,auth,pull}.rs`.

use std::net::SocketAddr;
use std::time::Duration;

use bytes::BytesMut;
use nibble_core::{DeviceId, DeviceKind, DiagnosticEvent, PinFailure, SessionEnd};
use nibble_crypto::{Identity, PublicKey};
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{
    CapabilityUpdate, Envelope, Error as ErrorMsg, ErrorCode, Ping, StreamHeader, StreamKind,
    envelope,
};
use nibble_testkit::harness::{Net, Peer, pair};
use nibble_testkit::raw::{Raw, RawSession, close_code, stored_identity, write_env};
use nibble_transport::{CloseCode, StreamCode, Via};
use tokio::runtime::Runtime;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

/// V (p0) paired with H (p1) and M (p2); M is stopped and scripted.
struct Arena {
    net: Net,
    rt: Runtime,
    m_identity: Identity,
    v_addr: SocketAddr,
    v_pk: PublicKey,
    m_id: DeviceId,
    h_connected_before: u32,
    /// Number of diagnostic events at V before the attack starts.
    mark: std::cell::Cell<usize>,
    /// How the scripted client connects.
    via: Via,
}

/// The same attack over UDP and over TCP (03 §3.9).
fn arenas() -> impl Iterator<Item = Arena> {
    [Via::Udp, Via::Tcp].into_iter().map(Arena::new)
}

impl Arena {
    fn new(via: Via) -> Arena {
        let mut net = Net::new(&[DeviceKind::Desktop; 3]);
        pair(&net.peers[0], &net.peers[1]);
        pair(&net.peers[0], &net.peers[2]);
        net.peers[2].stop();
        let m_identity = stored_identity(&net.peers[2].dir);
        let v = &net.peers[0];
        let v_addr = v.addr();
        let v_pk = {
            // V's public key as M pinned it: derive from V's identity file.
            stored_identity(&v.dir).public_key()
        };
        let m_id = m_identity.device_id();
        v.wait_until("M offline", |o| {
            o.peers
                .get(&m_id)
                .is_some_and(|p| p.state != nibble_core::PeerState::Connected)
        });
        let h_connected_before = v.observe(|o| o.connected_count[&net.peers[1].id()]);
        Arena {
            net,
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            m_identity,
            v_addr,
            v_pk,
            m_id,
            h_connected_before,
            mark: std::cell::Cell::new(0),
            via,
        }
    }

    fn v(&self) -> &Peer {
        &self.net.peers[0]
    }

    fn h(&self) -> &Peer {
        &self.net.peers[1]
    }

    /// A raw client with M's identity, and the victim's address and key.
    fn client(&self) -> (Raw, PublicKey, SocketAddr) {
        self.mark.set(self.v().observe(|o| o.diag.len()));
        let _g = self.rt.enter();
        let id = Identity::from_secret_bytes(&self.m_identity.secret_bytes()[..]).unwrap();
        (Raw::over(self.via, id), self.v_pk, self.v_addr)
    }

    /// V still has its one session with H and still syncs with it, both ways.
    fn assert_victim_unharmed(&self, tag: &str) {
        let (v, h) = (self.v(), self.h());
        let now = v.observe(|o| o.connected_count[&h.id()]);
        assert_eq!(
            now, self.h_connected_before,
            "{tag}: V's session with H was reset"
        );
        let a = format!("V to H after {tag}");
        v.copy(&a);
        h.wait_clipboard(&a);
        let b = format!("H to V after {tag}");
        h.copy(&b);
        v.wait_clipboard(&b);
    }

    /// Wait for the end of V's session with M and return why.
    fn wait_m_session_down(&self) -> SessionEnd {
        let (m, mark) = (self.m_id, self.mark.get());
        let mut reason = None;
        self.v().wait_until("session with M to end", |o| {
            reason = o.diag.iter().skip(mark).rev().find_map(|e| match e {
                DiagnosticEvent::SessionDown { peer, reason } if *peer == m => Some(*reason),
                _ => None,
            });
            reason.is_some()
        });
        reason.unwrap()
    }

    fn wait_m_session_up(&self) {
        let (m, mark) = (self.m_id, self.mark.get());
        self.v().wait_until("session with M", |o| {
            o.diag
                .iter()
                .skip(mark)
                .any(|e| matches!(e, DiagnosticEvent::SessionUp { peer, .. } if *peer == m))
        });
    }
}

/// Wrong first message: anything but `Hello` on a new control stream is a protocol violation.
#[test]
fn wrong_first_message_closes_with_protocol_violation() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let conn = raw
                .session(&pk, addr)
                .await
                .expect("handshake succeeds for a pinned key");
            let (mut send, _recv) = conn.open_bi().await.unwrap();
            let ping = Envelope {
                msg_id: 1,
                body: Some(envelope::Body::Ping(Ping { nonce: 7 })),
            };
            write_env(&mut send, &ping).await;
            assert_eq!(
                close_code(&conn).await,
                Some(CloseCode::ProtocolViolation.as_u64())
            );
        });
        a.assert_victim_unharmed("wrong first message");
    }
}

/// A body that is not a valid protobuf message: protocol violation.
#[test]
fn garbage_after_hello_closes_with_protocol_violation() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            // A well-formed frame (length 5) whose body is not protobuf.
            s.send
                .write_all(&[5, 0xff, 0xff, 0xff, 0xff, 0xff])
                .await
                .unwrap();
            assert_eq!(
                close_code(&s.conn).await,
                Some(CloseCode::ProtocolViolation.as_u64())
            );
        });
        assert_eq!(
            a.wait_m_session_down(),
            SessionEnd::LocalClosed(CloseCode::ProtocolViolation)
        );
        a.assert_victim_unharmed("garbage frame");
    }
}

/// An unknown or unsupported unidirectional stream kind is reset with `UNKNOWN_STREAM_KIND`;
/// the session itself survives (03 §3.7).
#[test]
fn unknown_stream_kind_is_reset_and_the_session_survives() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            for kind in [StreamKind::File as i32, 99, 0] {
                let mut send = s.conn.open_uni().await.unwrap();
                let mut buf = BytesMut::new();
                StreamHeader {
                    kind,
                    transfer_id: 1,
                    size: 3,
                }
                .encode_frame(&mut buf)
                .unwrap();
                send.write_all(&buf).await.unwrap();
                send.write_all(b"abc").await.unwrap();
                let code = timeout(WAIT, send.stopped()).await.unwrap().unwrap();
                assert_eq!(
                    code.map(|c| c.into_inner()),
                    Some(StreamCode::UnknownStreamKind.as_u64()),
                    "kind {kind}"
                );
            }
            // A second bidirectional stream is refused the same way.
            let (mut send, mut recv) = s.conn.open_bi().await.unwrap();
            send.write_all(b"x").await.unwrap();
            match timeout(WAIT, recv.read(&mut [0u8; 8])).await.unwrap() {
                Err(quinn::ReadError::Reset(c)) => {
                    assert_eq!(c.into_inner(), StreamCode::UnknownStreamKind.as_u64())
                }
                other => panic!("{other:?}"),
            }
            assert!(s.conn.close_reason().is_none(), "the session survives");
            // And the control stream still works.
            s.send_body(envelope::Body::Ping(Ping { nonce: 1 })).await;
            let mut got_pong = false;
            while let Ok(Some(e)) = timeout(WAIT, s.read()).await {
                if matches!(e.body, Some(envelope::Body::Pong(_))) {
                    got_pong = true;
                    break;
                }
            }
            assert!(got_pong);
        });
        a.assert_victim_unharmed("unknown stream kinds");
    }
}

/// A flood of `Ping`s closes the connection with `RATE_LIMITED`.
#[test]
fn ping_flood_closes_with_rate_limited() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            for nonce in 0..300 {
                s.send_body(envelope::Body::Ping(Ping { nonce })).await;
            }
            assert_eq!(
                close_code(&s.conn).await,
                Some(CloseCode::RateLimited.as_u64())
            );
        });
        assert_eq!(
            a.wait_m_session_down(),
            SessionEnd::LocalClosed(CloseCode::RateLimited)
        );
        a.assert_victim_unharmed("ping flood");
    }
}

/// A flood of `CapabilityUpdate`s closes the connection with `RATE_LIMITED` as well.
#[test]
fn capability_update_flood_closes_with_rate_limited() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            for _ in 0..300 {
                s.send_body(envelope::Body::CapUpdate(CapabilityUpdate {
                    caps: nibble_transport::default_caps(),
                }))
                .await;
            }
            assert_eq!(
                close_code(&s.conn).await,
                Some(CloseCode::RateLimited.as_u64())
            );
        });
        assert_eq!(
            a.wait_m_session_down(),
            SessionEnd::LocalClosed(CloseCode::RateLimited)
        );
        a.assert_victim_unharmed("capability update flood");
    }
}

/// A flood of `Error` messages is not a reason to close (they are only logged, rate limited)
/// and must not disturb the victim's other sessions.
#[test]
fn error_flood_is_absorbed() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            for _ in 0..300 {
                s.send_body(envelope::Body::Error(ErrorMsg {
                    code: ErrorCode::BadRequest as i32,
                    ref_msg_id: 0,
                    detail: "flood".repeat(20),
                }))
                .await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                s.conn.close_reason().is_none(),
                "Errors alone do not close the session"
            );
        });
        a.wait_m_session_up();
        a.assert_victim_unharmed("error flood");
    }
}

/// A control frame over 64 KiB closes the connection with `FRAME_TOO_LARGE` before the body is
/// buffered.
#[test]
fn oversize_frame_closes_with_frame_too_large() {
    for a in arenas() {
        let (raw, pk, addr) = a.client();
        a.rt.block_on(async {
            let mut s = RawSession::open(&raw, &pk, addr).await;
            let mut buf = BytesMut::new();
            nibble_proto::frame::encode_varint(65_537, &mut buf);
            s.send.write_all(&buf).await.unwrap();
            assert_eq!(
                close_code(&s.conn).await,
                Some(CloseCode::FrameTooLarge.as_u64())
            );
        });
        assert_eq!(
            a.wait_m_session_down(),
            SessionEnd::LocalClosed(CloseCode::FrameTooLarge)
        );
        a.assert_victim_unharmed("oversize frame");
    }
}

/// An unpaired prober (a third identity nobody pinned) is refused in the TLS handshake: no
/// application byte is ever exchanged, `V` records an `UnknownClient` pin failure (which never
/// changes trust), and `V`'s sessions go on. The revoked-peer case (a once-paired key that was
/// removed) is `core_e2e::revoked_peer_is_rejected_at_the_tls_handshake` and
/// `nibble-transport/tests/auth.rs::pinned_client_is_rejected_after_revocation`.
#[test]
fn unpaired_prober_is_refused_in_the_handshake() {
    for a in arenas() {
        let before = a.v().core().diagnostics().pin_failures;
        let _g = a.rt.enter();
        let prober = Raw::over(a.via, Identity::generate());
        a.rt.block_on(async {
        let bad_cert = |e: &quinn::ConnectionError| {
            matches!(e, quinn::ConnectionError::ConnectionClosed(c) if u64::from(c.error_code) == 0x12a)
                || matches!(e, quinn::ConnectionError::TransportError(t) if u64::from(t.code) == 0x12a)
        };
        match prober.session(&a.v_pk, a.v_addr).await {
            Err(e) => assert!(bad_cert(&e), "{e:?}"),
            Ok(conn) => {
                let e = timeout(WAIT, conn.closed()).await.expect("closed");
                assert!(bad_cert(&e), "{e:?}");
                let st = conn.stats();
                assert_eq!(st.frame_rx.stream, 0, "no application bytes");
                assert_eq!(st.frame_rx.datagram, 0);
            }
        }
    });
        a.v().wait_until("pin failure", |o| {
            o.diag.iter().any(|e| {
                matches!(
                    e,
                    DiagnosticEvent::PinFailure {
                        kind: PinFailure::UnknownClient,
                        ..
                    }
                )
            })
        });
        let deadline = std::time::Instant::now() + WAIT;
        while a.v().core().diagnostics().pin_failures <= before {
            assert!(
                std::time::Instant::now() < deadline,
                "pin_failures counter did not move"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(a.v().core().peers().len(), 2, "trust is unchanged");
        a.assert_victim_unharmed("prober");
    }
}

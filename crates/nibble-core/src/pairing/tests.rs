// SPDX-License-Identifier: GPL-3.0-or-later
//! Rule tests for the pairing state machines (02 §2.2–2.4, 07 §7.1, ADR 0010 decision 4).

use std::net::SocketAddr;

use nibble_crypto::{
    ChannelBinding, CodeInitiator, DiscKey, Identity, PairingCode, PairingSecret,
    PairingTranscript, PairingUri,
};
use nibble_proto::v1::{
    DeviceKind, PairAccept, PairComplete, PairEnvelope, PairReject, PairRejectReason, PairRequest,
    pair_envelope,
};
use nibble_transport::{CloseCode, PairDialError};
use proptest::prelude::*;

use super::initiator::{Initiator, InitiatorEvent, InitiatorOutput, PairFailure};
use super::responder::{
    OpenError, RefuseReason, Responder, ResponderEvent, ResponderFailure, ResponderOutput,
    WindowEnd,
};
use super::sim::{self, CountingSecrets, FrameSel, MacSel, ShareSel, Step};
use super::{LocalInfo, MemoryPeerStore, PairClose, PairRole, PairingPolicy, PeerPaired, PeerSink};

mod code;

const T0: u64 = 1_000;

fn ident(b: u8) -> Identity {
    Identity::from_secret_bytes(&[b; 32]).unwrap()
}

fn local(id: &Identity, name: &str, kind: DeviceKind, dk: u8) -> LocalInfo {
    LocalInfo {
        pk: id.public_key(),
        name: name.into(),
        kind,
        disc_key: DiscKey::from_bytes(&[dk; 32]).unwrap(),
    }
}

fn r_addr() -> SocketAddr {
    "192.168.1.10:50000".parse().unwrap()
}

fn src(n: u8) -> SocketAddr {
    format!("192.168.1.{n}:50001").parse().unwrap()
}

fn e(n: u8) -> ChannelBinding {
    ChannelBinding::from_bytes([n; 32])
}

struct R {
    r: Responder<CountingSecrets>,
    id: Identity,
    out: Vec<ResponderOutput>,
}

impl R {
    fn new(policy: PairingPolicy) -> Self {
        let id = ident(0x52);
        let r = Responder::new(
            local(&id, "responder", DeviceKind::Phone, 0xAA),
            policy,
            CountingSecrets::default(),
        );
        Self {
            r,
            id,
            out: Vec::new(),
        }
    }

    fn v1() -> Self {
        Self::new(PairingPolicy::default())
    }

    fn drain(&mut self) -> Vec<ResponderOutput> {
        let mut v = Vec::new();
        while let Some(o) = self.r.poll_output() {
            v.push(o);
        }
        self.out.extend(v.iter().map(clone_out));
        v
    }

    fn open(&mut self, now: u64) -> PairingUri {
        let w = self.r.open(now, &[r_addr()]).unwrap();
        self.drain();
        PairingUri::parse(w.uri.expose()).unwrap()
    }

    fn connect(
        &mut self,
        now: u64,
        conn: u64,
        i: &Identity,
        e: &ChannelBinding,
        from: SocketAddr,
    ) -> Vec<ResponderOutput> {
        self.r
            .connection(now, conn, i.public_key(), e.clone(), from, true);
        self.drain()
    }

    fn frame(&mut self, now: u64, conn: u64, m: PairEnvelope) -> Vec<ResponderOutput> {
        self.r.frame(now, conn, m);
        self.drain()
    }
}

/// A cheap copy for the log of all outputs (Store/Send bodies are cloned).
fn clone_out(o: &ResponderOutput) -> ResponderOutput {
    match o {
        ResponderOutput::Send { conn, msg } => ResponderOutput::Send {
            conn: *conn,
            msg: msg.clone(),
        },
        ResponderOutput::Close { conn, how, linger } => ResponderOutput::Close {
            conn: *conn,
            how: *how,
            linger: *linger,
        },
        ResponderOutput::Store { conn, peer } => ResponderOutput::Store {
            conn: *conn,
            peer: peer.clone(),
        },
        ResponderOutput::StopOffering { window } => {
            ResponderOutput::StopOffering { window: *window }
        }
        ResponderOutput::Event(e) => ResponderOutput::Event(e.clone()),
    }
}

fn req_with(mac: Vec<u8>, v: u32, name: &str, dk: usize) -> PairEnvelope {
    PairEnvelope {
        body: Some(pair_envelope::Body::Req(PairRequest {
            v,
            mac,
            name: name.into(),
            kind: DeviceKind::Laptop as i32,
            disc_key: vec![0xBB; dk],
            ..Default::default()
        })),
    }
}

fn mac_i(s: &PairingSecret, e: &ChannelBinding, r: &Identity, i: &Identity) -> Vec<u8> {
    PairingTranscript {
        secret: s,
        binding: e,
        pk_r: &r.public_key(),
        pk_i: &i.public_key(),
    }
    .mac_i()
    .as_bytes()
    .to_vec()
}

fn valid_req(uri: &PairingUri, e: &ChannelBinding, r: &Identity, i: &Identity) -> PairEnvelope {
    req_with(mac_i(&uri.secret, e, r, i), 1, "initiator", 32)
}

fn done() -> PairEnvelope {
    PairEnvelope {
        body: Some(pair_envelope::Body::Done(PairComplete::default())),
    }
}

fn sends(out: &[ResponderOutput]) -> Vec<&PairEnvelope> {
    out.iter()
        .filter_map(|o| match o {
            ResponderOutput::Send { msg, .. } => Some(msg),
            _ => None,
        })
        .collect()
}

fn closes(out: &[ResponderOutput]) -> Vec<(u64, PairClose, bool)> {
    out.iter()
        .filter_map(|o| match o {
            ResponderOutput::Close { conn, how, linger } => Some((*conn, *how, *linger)),
            _ => None,
        })
        .collect()
}

fn reject_reason(m: &PairEnvelope) -> Option<PairRejectReason> {
    match &m.body {
        Some(pair_envelope::Body::Rej(r)) => PairRejectReason::try_from(r.reason).ok(),
        _ => None,
    }
}

fn window_closed(out: &[ResponderOutput]) -> Option<WindowEnd> {
    out.iter().find_map(|o| match o {
        ResponderOutput::Event(ResponderEvent::WindowClosed { reason, .. }) => Some(*reason),
        _ => None,
    })
}

fn refused(out: &[ResponderOutput]) -> Option<RefuseReason> {
    out.iter().find_map(|o| match o {
        ResponderOutput::Event(ResponderEvent::Refused { reason, .. }) => Some(*reason),
        _ => None,
    })
}

fn is_rejected_with(out: &[ResponderOutput], reason: PairRejectReason) -> bool {
    let s = sends(out);
    s.len() == 1
        && reject_reason(s[0]) == Some(reason)
        && closes(out) == vec![(closes(out)[0].0, PairClose::Failed, true)]
}

/// Pair one honest initiator to completion on R. Returns the store output.
fn complete_pairing(
    r: &mut R,
    now: u64,
    conn: u64,
    i: &Identity,
    uri: &PairingUri,
) -> Vec<ResponderOutput> {
    let e = e(conn as u8);
    assert!(r.connect(now, conn, i, &e, src(20)).is_empty());
    let out = r.frame(now, conn, valid_req(uri, &e, &r.id, i));
    assert!(matches!(
        sends(&out)[0].body,
        Some(pair_envelope::Body::Acc(_))
    ));
    let out = r.frame(now, conn, done());
    assert!(matches!(out[0], ResponderOutput::Store { .. }));
    r.r.stored(now, conn, true);
    r.drain()
}

// ---------------------------------------------------------------- responder: window

#[test]
fn no_connection_is_admitted_without_a_window() {
    let mut r = R::v1();
    let i = ident(1);
    let out = r.connect(T0, 1, &i, &e(1), src(20));
    assert_eq!(refused(&out), Some(RefuseReason::NoWindow));
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(sends(&out).is_empty());
}

#[test]
fn open_returns_the_generated_uri() {
    let mut r = R::v1();
    let w =
        r.r.open(T0, &[r_addr(), "[fe80::1]:50000".parse().unwrap()])
            .unwrap();
    assert_eq!(w.expires_at_ms, T0 + 120_000);
    assert_eq!(format!("{:?}", w.uri), "SecretUri(<redacted>)");
    let uri = PairingUri::parse(w.uri.expose()).unwrap();
    assert_eq!(uri.pk, r.id.public_key());
    assert_eq!(
        uri.addrs,
        vec![r_addr()],
        "link-local dropped by the generator"
    );
    assert_eq!(uri.name.as_deref(), Some("responder"));
    assert_eq!(uri.secret, PairingSecret::from_bytes(&[1; 16]).unwrap());
    assert!(matches!(
        r.r.open(T0, &[]),
        Err(OpenError::Uri(nibble_crypto::GenerateError::NoAddress))
    ));
}

#[test]
fn a_connection_over_tcp_leaves_no_address() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let (i, e1) = (ident(1), e(1));
    r.r.connection(T0, 1, i.public_key(), e1.clone(), src(20), false);
    r.drain();
    r.frame(T0 + 5, 1, valid_req(&uri, &e1, &r.id, &i));
    let out = r.frame(T0 + 10, 1, done());
    let ResponderOutput::Store { peer, .. } = &out[0] else {
        panic!("store expected")
    };
    assert!(peer.addrs.is_empty());
}

#[test]
fn happy_path_stores_only_after_pair_complete() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    let e1 = e(1);
    assert!(
        r.connect(T0, 1, &i, &e1, src(20)).is_empty(),
        "nothing sent on connect"
    );
    let out = r.frame(T0 + 5, 1, valid_req(&uri, &e1, &r.id, &i));
    let s = sends(&out);
    assert_eq!(s.len(), 1);
    let Some(pair_envelope::Body::Acc(acc)) = &s[0].body else {
        panic!("PairAccept expected")
    };
    let t = PairingTranscript {
        secret: &uri.secret,
        binding: &e1,
        pk_r: &r.id.public_key(),
        pk_i: &i.public_key(),
    };
    assert!(t.verify_mac_r(&acc.mac));
    assert_eq!(acc.name, "responder");
    assert_eq!(acc.kind, DeviceKind::Phone as i32);
    assert_eq!(acc.disc_key, vec![0xAA; 32]);
    assert!(closes(&out).is_empty());
    assert!(
        !out.iter()
            .any(|o| matches!(o, ResponderOutput::Store { .. }))
    );
    // The store happens only with PairComplete.
    let out = r.frame(T0 + 10, 1, done());
    let ResponderOutput::Store { conn: 1, peer } = &out[0] else {
        panic!("store expected")
    };
    assert_eq!(peer.pk, i.public_key());
    assert_eq!(peer.name, "initiator");
    assert_eq!(peer.kind, DeviceKind::Laptop);
    assert_eq!(peer.disc_key.as_bytes(), &[0xBB; 32]);
    assert_eq!(peer.addrs, vec![src(20)], "the observed source address");
    assert!(!peer.unconfirmed);
    assert_eq!(out.len(), 1, "nothing else until stored");
    r.r.stored(T0 + 11, 1, true);
    let out = r.drain();
    assert_eq!(closes(&out), vec![(1, PairClose::Paired, false)]);
    let info = out
        .iter()
        .find_map(|o| match o {
            ResponderOutput::Event(ResponderEvent::Paired { info, .. }) => Some(info.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(info.role, PairRole::Responder);
    assert_eq!(info.peer_fingerprint, i.public_key().fingerprint());
    assert_eq!(info.own_fingerprint, r.id.public_key().fingerprint());
    assert!(
        out.iter()
            .any(|o| matches!(o, ResponderOutput::StopOffering { window: 1 }))
    );
    assert_eq!(window_closed(&out), Some(WindowEnd::Paired));
    assert_eq!(r.r.window(), None);
    // At most one success per window: the window is gone.
    let out = r.connect(T0 + 12, 2, &ident(2), &e(2), src(21));
    assert_eq!(refused(&out), Some(RefuseReason::NoWindow));
}

// ---------------------------------------------------------------- responder: check order

#[test]
fn check_order_version_then_structure_then_mac() {
    let cases: Vec<(PairEnvelope, PairRejectReason)> = vec![
        // Version first: everything else wrong too.
        (
            req_with(vec![0; 3], 2, &"n".repeat(70), 5),
            PairRejectReason::UnsupportedVersion,
        ),
        (
            req_with(vec![0; 32], 0, "x", 32),
            PairRejectReason::UnsupportedVersion,
        ),
        // Structure next, even with a MAC that could never verify.
        (
            req_with(vec![0; 31], 1, "x", 32),
            PairRejectReason::BadRequest,
        ),
        (
            req_with(vec![0; 32], 1, "x", 31),
            PairRejectReason::BadRequest,
        ),
        (
            req_with(vec![0; 32], 1, "x", 33),
            PairRejectReason::BadRequest,
        ),
        (
            req_with(vec![0; 32], 1, &"n".repeat(65), 32),
            PairRejectReason::BadRequest,
        ),
        // Then the MAC.
        (
            req_with(vec![0; 32], 1, &"n".repeat(64), 32),
            PairRejectReason::AuthFailed,
        ),
    ];
    for (msg, want) in cases {
        let mut r = R::v1();
        r.open(T0);
        r.connect(T0, 1, &ident(1), &e(1), src(20));
        let out = r.frame(T0, 1, msg);
        assert!(is_rejected_with(&out, want), "{want:?}");
        assert!(matches!(
            out.last(),
            Some(ResponderOutput::Event(ResponderEvent::Rejected { reason, .. })) if *reason == want
        ));
    }
}

#[test]
fn wrong_mac_variants_are_auth_failed() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    let other = ident(2);
    let wrong_secret = PairingSecret::from_bytes(&[9; 16]).unwrap();
    let macs = [
        mac_i(&wrong_secret, &e(1), &r.id, &i),   // wrong s
        mac_i(&uri.secret, &e(9), &r.id, &i),     // other E (spliced connection)
        mac_i(&uri.secret, &e(1), &r.id, &other), // other pk_I (unknown key share)
        mac_i(&uri.secret, &e(1), &other, &i),    // other pk_R
        // mac_R reflected as mac_I
        PairingTranscript {
            secret: &uri.secret,
            binding: &e(1),
            pk_r: &r.id.public_key(),
            pk_i: &i.public_key(),
        }
        .mac_r()
        .as_bytes()
        .to_vec(),
    ];
    for (n, mac) in macs.into_iter().enumerate() {
        let conn = n as u64 + 1;
        r.connect(T0, conn, &i, &e(1), src(20));
        let out = r.frame(T0, conn, req_with(mac, 1, "i", 32));
        assert!(
            is_rejected_with(&out, PairRejectReason::AuthFailed),
            "case {n}"
        );
    }
}

#[test]
fn first_frame_other_than_request_is_bad_request() {
    let others = [
        done(),
        PairEnvelope { body: None },
        PairEnvelope {
            body: Some(pair_envelope::Body::Rej(PairReject { reason: 1 })),
        },
        PairEnvelope {
            body: Some(pair_envelope::Body::Acc(PairAccept {
                mac: vec![0; 32],
                name: "a".into(),
                kind: 1,
                disc_key: vec![0; 32],
            })),
        },
    ];
    for m in others {
        let mut r = R::v1();
        r.open(T0);
        r.connect(T0, 1, &ident(1), &e(1), src(20));
        let out = r.frame(T0, 1, m);
        assert!(is_rejected_with(&out, PairRejectReason::BadRequest));
        assert!(
            !out.iter()
                .any(|o| matches!(o, ResponderOutput::Store { .. }))
        );
    }
}

#[test]
fn nothing_identifying_is_sent_before_the_mac_check() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    let bad = [
        req_with(vec![0; 32], 7, "i", 32),
        req_with(vec![0; 30], 1, "i", 32),
        req_with(vec![0; 32], 1, "i", 32),
        done(),
    ];
    let mut conn = 0;
    for m in bad {
        conn += 1;
        let mut out = r.connect(T0, conn, &i, &e(1), src(20));
        out.extend(r.frame(T0, conn, m));
        for s in sends(&out) {
            // Only a PairReject with one of the three generic reasons, nothing else.
            let reason = reject_reason(s).expect("only PairReject");
            assert!(matches!(
                reason,
                PairRejectReason::AuthFailed
                    | PairRejectReason::BadRequest
                    | PairRejectReason::UnsupportedVersion
            ));
            let bytes = prost::Message::encode_to_vec(s);
            assert!(bytes.len() <= 4, "a bare reject: {bytes:?}");
        }
    }
    // A connection that never sends a request gets nothing at all.
    conn += 1;
    r.connect(T0, conn, &i, &e(1), src(20));
    r.r.tick(T0 + 10_000);
    let out = r.drain();
    assert!(sends(&out).is_empty());
    assert_eq!(closes(&out), vec![(conn, PairClose::Failed, false)]);
    // And after all of that, the secret still works (decision 4).
    let out = complete_pairing(&mut r, T0 + 10_001, 99, &i, &uri);
    assert_eq!(window_closed(&out), Some(WindowEnd::Paired));
}

// ---------------------------------------------------------------- decision 4

#[test]
fn v1_failures_neither_consume_the_secret_nor_lock_out() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    // Far more than three failures of every kind, from several sources.
    for n in 0..30u64 {
        let msg = match n % 3 {
            0 => req_with(vec![1; 32], 1, "x", 32),
            1 => req_with(vec![1; 32], 2, "x", 32),
            _ => req_with(vec![1; 5], 1, "x", 32),
        };
        r.connect(T0 + n, 100 + n, &i, &e(1), src(30 + (n % 5) as u8));
        r.frame(T0 + n, 100 + n, msg);
    }
    assert_eq!(r.r.window(), Some(1), "window stays open");
    assert!(
        !r.out
            .iter()
            .any(|o| matches!(o, ResponderOutput::Event(ResponderEvent::NewCode { .. })))
    );
    // The original secret still pairs.
    let out = complete_pairing(&mut r, T0 + 100, 1, &i, &uri);
    assert_eq!(window_closed(&out), Some(WindowEnd::Paired));
    // No lockout: a new window opens at once.
    assert!(r.r.open(T0 + 101, &[r_addr()]).is_ok());
}

#[test]
fn v1_failures_then_cancel_and_reopen_immediately() {
    let mut r = R::v1();
    r.open(T0);
    for n in 0..5u64 {
        r.connect(T0, n + 1, &ident(1), &e(1), src(20));
        r.frame(T0, n + 1, req_with(vec![1; 32], 1, "x", 32));
    }
    r.r.cancel(T0 + 1);
    assert_eq!(window_closed(&r.drain()), Some(WindowEnd::Cancelled));
    assert!(r.r.open(T0 + 2, &[r_addr()]).is_ok());
}

// ---------------------------------------------------------------- deadlines

#[test]
fn pair_request_deadline_is_ten_seconds() {
    let mut r = R::v1();
    r.open(T0);
    r.connect(T0, 1, &ident(1), &e(1), src(20));
    assert_eq!(r.r.next_deadline(), Some(T0 + 10_000));
    r.r.tick(T0 + 9_999);
    assert!(r.drain().is_empty());
    r.r.tick(T0 + 10_000);
    let out = r.drain();
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(sends(&out).is_empty());
    assert_eq!(r.r.window(), Some(1), "a timeout is not a failure");
    // A late frame is ignored.
    assert!(r.frame(T0 + 10_001, 1, done()).is_empty());
}

#[test]
fn pair_complete_deadline_stores_nothing_and_ends_the_window() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    r.connect(T0, 1, &i, &e(1), src(20));
    r.frame(T0 + 100, 1, valid_req(&uri, &e(1), &r.id, &i));
    assert_eq!(r.r.next_deadline(), Some(T0 + 100 + 10_000));
    r.r.tick(T0 + 100 + 9_999);
    assert!(r.drain().is_empty());
    r.r.tick(T0 + 100 + 10_000);
    let out = r.drain();
    assert!(
        !out.iter()
            .any(|o| matches!(o, ResponderOutput::Store { .. }))
    );
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(out.iter().any(|o| matches!(
        o,
        ResponderOutput::Event(ResponderEvent::Failed {
            reason: ResponderFailure::Timeout,
            ..
        })
    )));
    assert_eq!(window_closed(&out), Some(WindowEnd::Incomplete));
    // `s` is used up: a second device with the same URI cannot pair.
    let out = r.connect(T0 + 20_000, 2, &ident(2), &e(2), src(21));
    assert_eq!(refused(&out), Some(RefuseReason::NoWindow));
}

#[test]
fn accepted_connection_failures_store_nothing() {
    let frames = [
        (
            PairEnvelope {
                body: Some(pair_envelope::Body::Rej(PairReject { reason: 1 })),
            },
            ResponderFailure::PeerRejected,
        ),
        (
            req_with(vec![0; 32], 1, "x", 32),
            ResponderFailure::BadFrame,
        ),
        (PairEnvelope { body: None }, ResponderFailure::BadFrame),
    ];
    for (m, why) in frames {
        let mut r = R::v1();
        let uri = r.open(T0);
        let i = ident(1);
        r.connect(T0, 1, &i, &e(1), src(20));
        r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &i));
        let out = r.frame(T0, 1, m);
        assert!(
            !out.iter()
                .any(|o| matches!(o, ResponderOutput::Store { .. }))
        );
        assert!(out.iter().any(|o| matches!(o, ResponderOutput::Event(ResponderEvent::Failed { reason, .. }) if *reason == why)));
        assert_eq!(window_closed(&out), Some(WindowEnd::Incomplete));
    }
    // Connection lost after PairAccept.
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    r.connect(T0, 1, &i, &e(1), src(20));
    r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &i));
    r.r.closed(T0, 1);
    let out = r.drain();
    assert!(closes(&out).is_empty());
    assert_eq!(window_closed(&out), Some(WindowEnd::Incomplete));
}

#[test]
fn store_failure_closes_with_pairing_failed() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    r.connect(T0, 1, &i, &e(1), src(20));
    r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &i));
    r.frame(T0, 1, done());
    r.r.stored(T0, 1, false);
    let out = r.drain();
    assert_eq!(closes(&out)[0], (1, PairClose::Failed, false));
    assert_eq!(window_closed(&out), Some(WindowEnd::Incomplete));
}

#[test]
fn expiry_after_120_s_without_renewal() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    r.connect(T0 + 115_000, 1, &i, &e(1), src(20));
    assert_eq!(r.r.next_deadline(), Some(T0 + 120_000));
    r.r.tick(T0 + 119_999);
    assert!(r.drain().is_empty());
    r.r.tick(T0 + 120_000);
    let out = r.drain();
    assert_eq!(window_closed(&out), Some(WindowEnd::Expired));
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(
        out.iter()
            .any(|o| matches!(o, ResponderOutput::StopOffering { window: 1 }))
    );
    assert!(
        !out.iter()
            .any(|o| matches!(o, ResponderOutput::Event(ResponderEvent::NewCode { .. })))
    );
    assert_eq!(r.r.window(), None);
    assert_eq!(r.r.next_deadline(), None);
    let out = r.connect(T0 + 120_001, 2, &i, &e(2), src(20));
    assert_eq!(refused(&out), Some(RefuseReason::NoWindow));
    let _ = uri;
}

/// SR2-02: the 120 s lifetime holds even when the caller's timer has not fired yet: a
/// connection or a `PairRequest` that arrives after expiry never meets a live secret.
#[test]
fn expiry_is_enforced_without_a_tick() {
    // A request on a connection admitted before expiry, arriving after it: no PairAccept.
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    assert!(r.connect(T0 + 119_000, 1, &i, &e(1), src(20)).is_empty());
    let out = r.frame(T0 + 120_000, 1, valid_req(&uri, &e(1), &r.id, &i));
    assert_eq!(window_closed(&out), Some(WindowEnd::Expired));
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(sends(&out).is_empty(), "nothing sent after expiry");
    assert!(!out.iter().any(|o| matches!(
        o,
        ResponderOutput::Event(ResponderEvent::Authenticated { .. })
    )));
    assert_eq!(r.r.window(), None);

    // A new connection after expiry: refused, and the window ends.
    let mut r = R::v1();
    r.open(T0);
    let out = r.connect(T0 + 120_000, 1, &i, &e(1), src(20));
    assert_eq!(window_closed(&out), Some(WindowEnd::Expired));
    assert_eq!(refused(&out), Some(RefuseReason::NoWindow));
    assert_eq!(r.r.connections(), 0);
}

#[test]
fn an_accepted_connection_may_finish_after_expiry() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let i = ident(1);
    r.connect(T0 + 119_000, 1, &i, &e(1), src(20));
    r.frame(T0 + 119_500, 1, valid_req(&uri, &e(1), &r.id, &i));
    r.r.tick(T0 + 121_000);
    assert!(r.drain().is_empty(), "s was consumed before it expired");
    let out = r.frame(T0 + 122_000, 1, done());
    assert!(matches!(out[0], ResponderOutput::Store { .. }));
}

// ---------------------------------------------------------------- concurrency

#[test]
fn at_most_two_pairing_connections() {
    let mut r = R::v1();
    r.open(T0);
    assert!(r.connect(T0, 1, &ident(1), &e(1), src(20)).is_empty());
    assert!(r.connect(T0, 2, &ident(2), &e(2), src(21)).is_empty());
    let out = r.connect(T0, 3, &ident(3), &e(3), src(22));
    assert_eq!(refused(&out), Some(RefuseReason::TooManyConnections));
    assert_eq!(closes(&out), vec![(3, PairClose::Failed, false)]);
    // A slot frees when one ends.
    r.r.closed(T0, 1);
    assert!(r.connect(T0, 4, &ident(3), &e(4), src(22)).is_empty());
}

/// SR4-03: one device cannot hold both places, and being refused costs it nothing.
#[test]
fn one_pairing_connection_per_source() {
    let addr = |s: &str| -> SocketAddr { s.parse().unwrap() };
    for (first, same, other) in [
        (src(20), addr("192.168.1.20:6000"), src(21)),
        (
            addr("[2001:db8:1:2::1]:5000"),
            addr("[2001:db8:1:2:ffff::9]:5000"),
            addr("[2001:db8:1:3::1]:5000"),
        ),
    ] {
        let mut r = R::v1();
        r.open(T0);
        assert!(r.connect(T0, 1, &ident(1), &e(1), first).is_empty());
        for n in 10..30 {
            let out = r.connect(T0, n, &ident(2), &e(2), same);
            assert_eq!(refused(&out), Some(RefuseReason::TooManyConnections));
            assert_eq!(closes(&out), vec![(n, PairClose::Failed, false)]);
        }
        assert!(r.connect(T0, 2, &ident(3), &e(3), other).is_empty());
        // The first one was lost without a close: its place is free at the step deadline.
        r.r.tick(T0 + 10_000);
        r.drain();
        assert!(
            r.connect(T0 + 10_000, 3, &ident(1), &e(4), same).is_empty(),
            "the refusals took no token"
        );
        // After a close it is free at once.
        r.r.closed(T0 + 10_000, 3);
        assert!(
            r.connect(T0 + 10_000, 4, &ident(1), &e(5), first)
                .is_empty()
        );
    }
}

/// SR4-03: an attacker with one address is slow in both steps and back at once, while a code is
/// shown. Another device gets in whenever it tries.
#[test]
fn a_slow_device_does_not_keep_others_out() {
    let mut r = R::v1();
    r.r.open_code(T0).unwrap();
    r.drain();
    let (slow, honest) = (ident(1), ident(2));
    let guess = PairingCode::parse("99999999").unwrap();
    let share = CodeInitiator::start(&guess, &e(1), &r.id.public_key(), &slow.public_key());
    let mut conn = 0;
    let mut since = Vec::new();
    for at in (T0..T0 + 119_000).step_by(500) {
        r.r.tick(at);
        r.drain();
        // The first message after 9.5 s, the second never.
        since.retain(|(_, t)| at - t < 19_500);
        for (c, t) in &since {
            if at - t == 9_500 {
                r.frame(at, *c, super::code_request(share.share()));
            }
        }
        for _ in 0..2 {
            conn += 1;
            if r.connect(at, conn, &slow, &e(1), src(20)).is_empty() {
                since.push((conn, at));
            }
        }
        if (at - T0) % 10_000 == 5_000 {
            conn += 1;
            let out = r.connect(at, conn, &honest, &e(2), src(21));
            assert_eq!(refused(&out), None, "after {} ms", at - T0);
            r.r.closed(at, conn);
        }
    }
}

#[test]
fn one_request_at_a_time_and_busy_requests_consume_nothing() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let (a, b) = (ident(1), ident(2));
    r.connect(T0, 1, &a, &e(1), src(20));
    r.connect(T0, 2, &b, &e(2), src(21));
    // A passes; B, still waiting, is closed with PAIRING_FAILED and no PairReject.
    let out = r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &a));
    assert_eq!(sends(&out).len(), 1);
    assert_eq!(closes(&out), vec![(2, PairClose::Failed, false)]);
    assert_eq!(refused(&out), Some(RefuseReason::Busy));
    // B's late request is ignored; a new connection is refused while A completes.
    assert!(r.frame(T0, 2, valid_req(&uri, &e(2), &r.id, &b)).is_empty());
    let out = r.connect(T0, 3, &b, &e(3), src(21));
    assert_eq!(refused(&out), Some(RefuseReason::Busy));
    let out = r.frame(T0, 1, done());
    assert!(matches!(out[0], ResponderOutput::Store { .. }));
}

#[test]
fn own_key_is_refused() {
    let mut r = R::v1();
    r.open(T0);
    let me = ident(0x52);
    let out = r.connect(T0, 1, &me, &e(1), src(20));
    assert_eq!(refused(&out), Some(RefuseReason::OwnKey));
}

#[test]
fn per_source_rate_limit() {
    let mut r = R::v1();
    r.open(T0);
    let i = ident(1);
    for n in 1..=6 {
        assert!(r.connect(T0, n, &i, &e(1), src(20)).is_empty(), "token {n}");
        r.r.closed(T0, n);
    }
    let out = r.connect(T0, 7, &i, &e(1), src(20));
    assert_eq!(refused(&out), Some(RefuseReason::SourceRate));
    // Another source is not affected; IPv4 sources are per address.
    assert!(r.connect(T0, 8, &i, &e(1), src(21)).is_empty());
    r.r.closed(T0, 8);
    // One token comes back every 10 s.
    let out = r.connect(T0 + 9_999, 9, &i, &e(1), src(20));
    assert_eq!(refused(&out), Some(RefuseReason::SourceRate));
    assert!(r.connect(T0 + 10_000, 10, &i, &e(1), src(20)).is_empty());
}

#[test]
fn per_source_rate_limit_keys_ipv6_by_slash_64() {
    let mut r = R::v1();
    r.open(T0);
    let i = ident(1);
    for n in 1..=6u64 {
        let a: SocketAddr = format!("[2001:db8:1:2::{n:x}]:5000").parse().unwrap();
        assert!(r.connect(T0, n, &i, &e(1), a).is_empty());
        r.r.closed(T0, n);
    }
    let same64: SocketAddr = "[2001:db8:1:2:ffff::1]:5000".parse().unwrap();
    assert_eq!(
        refused(&r.connect(T0, 7, &i, &e(1), same64)),
        Some(RefuseReason::SourceRate)
    );
    let other64: SocketAddr = "[2001:db8:1:3::1]:5000".parse().unwrap();
    assert!(r.connect(T0, 8, &i, &e(1), other64).is_empty());
}

#[test]
fn source_table_is_bounded() {
    let mut r = R::new(PairingPolicy {
        max_sources: 2,
        ..PairingPolicy::default()
    });
    r.open(T0);
    let i = ident(1);
    assert!(r.connect(T0, 1, &i, &e(1), src(20)).is_empty());
    r.r.closed(T0, 1);
    assert!(r.connect(T0, 2, &i, &e(1), src(21)).is_empty());
    r.r.closed(T0, 2);
    assert_eq!(
        refused(&r.connect(T0, 3, &i, &e(1), src(22))),
        Some(RefuseReason::SourceRate)
    );
    // Once a bucket is full again, its entry can go.
    assert!(r.connect(T0 + 10_000, 4, &i, &e(1), src(22)).is_empty());
}

// ---------------------------------------------------------------- cancel / replace

#[test]
fn cancel_closes_everything_and_rejects_the_accepted_one_with_cancelled() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let (a, b) = (ident(1), ident(2));
    r.connect(T0, 1, &a, &e(1), src(20));
    r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &a));
    r.r.cancel(T0 + 1);
    let out = r.drain();
    let s = sends(&out);
    assert_eq!(s.len(), 1);
    assert_eq!(reject_reason(s[0]), Some(PairRejectReason::Cancelled));
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, true)]);
    assert_eq!(window_closed(&out), Some(WindowEnd::Cancelled));
    // A waiting (unauthenticated) connection gets no reason at all.
    let mut r = R::v1();
    r.open(T0);
    r.connect(T0, 1, &b, &e(1), src(20));
    r.r.cancel(T0 + 1);
    let out = r.drain();
    assert!(sends(&out).is_empty());
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
}

#[test]
fn a_peer_being_stored_survives_cancel() {
    let mut r = R::v1();
    let uri = r.open(T0);
    let a = ident(1);
    r.connect(T0, 1, &a, &e(1), src(20));
    r.frame(T0, 1, valid_req(&uri, &e(1), &r.id, &a));
    r.frame(T0, 1, done());
    r.r.cancel(T0 + 1);
    let out = r.drain();
    assert!(closes(&out).is_empty());
    assert_eq!(r.r.next_deadline(), None);
    r.r.stored(T0 + 2, 1, true);
    let out = r.drain();
    assert_eq!(closes(&out), vec![(1, PairClose::Paired, false)]);
}

#[test]
fn opening_a_new_window_replaces_the_old_one() {
    let mut r = R::v1();
    let old = r.open(T0);
    let a = ident(1);
    r.connect(T0, 1, &a, &e(1), src(20));
    let w = r.r.open(T0 + 1, &[r_addr()]).unwrap();
    let out = r.drain();
    assert_eq!(window_closed(&out), Some(WindowEnd::Replaced));
    assert_eq!(closes(&out), vec![(1, PairClose::Failed, false)]);
    assert!(
        out.iter()
            .any(|o| matches!(o, ResponderOutput::StopOffering { window: 1 }))
    );
    assert_eq!(w.window, 2);
    // The old secret no longer verifies.
    r.connect(T0 + 2, 2, &a, &e(2), src(20));
    let out = r.frame(T0 + 2, 2, valid_req(&old, &e(2), &r.id, &a));
    assert!(is_rejected_with(&out, PairRejectReason::AuthFailed));
}

#[test]
fn clock_going_backwards_is_harmless() {
    let mut r = R::v1();
    let uri = r.open(10_000);
    let a = ident(1);
    r.connect(5_000, 1, &a, &e(1), src(20));
    assert_eq!(r.r.next_deadline(), Some(20_000));
    r.r.tick(0);
    assert!(r.drain().is_empty());
    let out = r.frame(1, 1, valid_req(&uri, &e(1), &r.id, &a));
    assert_eq!(sends(&out).len(), 1);
}

#[test]
fn role_neutral_any_kind_can_respond() {
    for kind in [
        DeviceKind::Phone,
        DeviceKind::Tablet,
        DeviceKind::Desktop,
        DeviceKind::Laptop,
        DeviceKind::Unspecified,
    ] {
        let id = ident(0x52);
        let mut r = R {
            r: Responder::new(
                local(&id, "r", kind, 1),
                PairingPolicy::default(),
                CountingSecrets::default(),
            ),
            id,
            out: Vec::new(),
        };
        let uri = r.open(T0);
        let out = complete_pairing(&mut r, T0, 1, &ident(1), &uri);
        assert_eq!(window_closed(&out), Some(WindowEnd::Paired), "{kind:?}");
    }
}

// ---------------------------------------------------------------- initiator

fn i_drain(i: &mut Initiator) -> Vec<InitiatorOutput> {
    let mut v = Vec::new();
    while let Some(o) = i.poll_output() {
        v.push(o);
    }
    v
}

fn finished(out: &[InitiatorOutput]) -> Option<Result<Box<super::PairedInfo>, PairFailure>> {
    out.iter().find_map(|o| match o {
        InitiatorOutput::Event(InitiatorEvent::Finished(r)) => Some(r.clone()),
        _ => None,
    })
}

struct Pair {
    r_id: Identity,
    i_id: Identity,
    uri: PairingUri,
}

fn pair_setup() -> Pair {
    let r_id = ident(0x52);
    let uri = PairingUri::generate(
        r_id.public_key(),
        PairingSecret::from_bytes(&[5; 16]).unwrap(),
        &[r_addr(), "10.0.0.2:50000".parse().unwrap()],
        Some("hint"),
    )
    .unwrap();
    Pair {
        r_id,
        i_id: ident(1),
        uri,
    }
}

fn i_local(p: &Pair) -> LocalInfo {
    local(&p.i_id, "initiator", DeviceKind::Desktop, 0xCC)
}

fn accept_msg(p: &Pair, e: &ChannelBinding, name: &str) -> PairEnvelope {
    let mac = PairingTranscript {
        secret: &p.uri.secret,
        binding: e,
        pk_r: &p.r_id.public_key(),
        pk_i: &p.i_id.public_key(),
    }
    .mac_r();
    PairEnvelope {
        body: Some(pair_envelope::Body::Acc(PairAccept {
            mac: mac.as_bytes().to_vec(),
            name: name.into(),
            kind: DeviceKind::Phone as i32,
            disc_key: vec![0xDD; 32],
        })),
    }
}

fn started(p: &Pair) -> Initiator {
    let mut i =
        Initiator::start(T0, &p.uri.to_uri(), i_local(p), PairingPolicy::default()).unwrap();
    let out = i_drain(&mut i);
    let InitiatorOutput::Dial { pk, addrs } = &out[0] else {
        panic!("dial first")
    };
    assert_eq!(*pk, Some(p.r_id.public_key()));
    assert_eq!(*addrs, p.uri.addrs);
    i
}

#[test]
fn initiator_refuses_invalid_and_own_links() {
    let p = pair_setup();
    let l = i_local(&p);
    assert!(matches!(
        Initiator::start(T0, "nibble://pair?v=2", l.clone(), PairingPolicy::default()),
        Err(PairFailure::InvalidLink(_))
    ));
    assert!(matches!(
        Initiator::start(
            T0,
            "https://example.org/",
            l.clone(),
            PairingPolicy::default()
        ),
        Err(PairFailure::InvalidLink(nibble_crypto::UriError::BadScheme))
    ));
    let own = PairingUri {
        pk: p.i_id.public_key(),
        ..p.uri.clone()
    };
    assert_eq!(
        Initiator::start(T0, &own.to_uri(), l, PairingPolicy::default()).unwrap_err(),
        PairFailure::OwnLink
    );
}

#[test]
fn initiator_happy_path_stores_unconfirmed_before_pair_complete() {
    let p = pair_setup();
    let mut i = started(&p);
    let e1 = e(7);
    i.dialed(T0, p.r_id.public_key(), e1.clone(), r_addr());
    let out = i_drain(&mut i);
    let InitiatorOutput::Send(PairEnvelope {
        body: Some(pair_envelope::Body::Req(req)),
    }) = &out[0]
    else {
        panic!("PairRequest first")
    };
    assert_eq!(req.v, 1);
    assert_eq!(req.name, "initiator");
    assert_eq!(req.kind, DeviceKind::Desktop as i32);
    assert_eq!(req.disc_key, vec![0xCC; 32]);
    assert!(
        PairingTranscript {
            secret: &p.uri.secret,
            binding: &e1,
            pk_r: &p.r_id.public_key(),
            pk_i: &p.i_id.public_key(),
        }
        .verify_mac_i(&req.mac)
    );
    assert_eq!(i.next_deadline(), Some(T0 + 10_000));
    i.frame(T0 + 1, accept_msg(&p, &e1, "real name"));
    let out = i_drain(&mut i);
    let store = out
        .iter()
        .find_map(|o| match o {
            InitiatorOutput::Store(peer) => Some(peer.clone()),
            _ => None,
        })
        .expect("store before PairComplete");
    assert!(!out.iter().any(|o| matches!(o, InitiatorOutput::Send(_))));
    assert_eq!(store.pk, p.r_id.public_key());
    assert_eq!(
        store.name, "real name",
        "PairAccept's name replaces the hint"
    );
    assert_eq!(store.kind, DeviceKind::Phone);
    assert_eq!(store.disc_key.as_bytes(), &[0xDD; 32]);
    assert_eq!(store.addrs, p.uri.addrs);
    assert!(store.unconfirmed);
    i.stored(T0 + 2, true);
    let out = i_drain(&mut i);
    assert!(matches!(
        &out[0],
        InitiatorOutput::Send(PairEnvelope {
            body: Some(pair_envelope::Body::Done(_))
        })
    ));
    assert!(finished(&out).is_none(), "waits for R's close");
    i.closed(T0 + 3, Some(CloseCode::Paired));
    let r = finished(&i_drain(&mut i)).unwrap().unwrap();
    assert!(r.peer_confirmed);
    assert_eq!(r.role, PairRole::Initiator);
    assert_eq!(r.peer_fingerprint, p.r_id.public_key().fingerprint());
    assert_eq!(r.own_fingerprint, p.i_id.public_key().fingerprint());
    assert!(i.is_finished());
}

#[test]
fn initiator_without_paired_close_is_unconfirmed() {
    let p = pair_setup();
    for how in ["closed-other", "timeout"] {
        let mut i = started(&p);
        i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
        i.frame(T0, accept_msg(&p, &e(7), "r"));
        i.stored(T0, true);
        i_drain(&mut i);
        let out = if how == "timeout" {
            i.tick(T0 + 9_999);
            assert!(i_drain(&mut i).is_empty());
            i.tick(T0 + 10_000);
            i_drain(&mut i)
        } else {
            i.closed(T0, Some(CloseCode::PairingFailed));
            i_drain(&mut i)
        };
        let r = finished(&out).unwrap().unwrap();
        assert!(!r.peer_confirmed, "{how}");
    }
}

#[test]
fn initiator_checks_pair_accept() {
    let p = pair_setup();
    let bad_struct = |f: &dyn Fn(&mut PairAccept)| {
        let mut m = accept_msg(&p, &e(7), "r");
        if let Some(pair_envelope::Body::Acc(a)) = &mut m.body {
            f(a);
        }
        m
    };
    let cases = vec![
        (
            bad_struct(&|a| a.mac.truncate(31)),
            PairRejectReason::BadRequest,
            PairFailure::BadResponse,
        ),
        (
            bad_struct(&|a| a.disc_key.push(0)),
            PairRejectReason::BadRequest,
            PairFailure::BadResponse,
        ),
        (
            bad_struct(&|a| a.name = "n".repeat(65)),
            PairRejectReason::BadRequest,
            PairFailure::BadResponse,
        ),
        (
            bad_struct(&|a| a.mac[0] ^= 1),
            PairRejectReason::AuthFailed,
            PairFailure::ResponderAuthFailed,
        ),
        // An Accept made for another connection (other E).
        (
            accept_msg(&p, &e(8), "r"),
            PairRejectReason::AuthFailed,
            PairFailure::ResponderAuthFailed,
        ),
    ];
    for (m, reason, why) in cases {
        let mut i = started(&p);
        i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
        i_drain(&mut i);
        i.frame(T0, m);
        let out = i_drain(&mut i);
        assert!(
            !out.iter().any(|o| matches!(o, InitiatorOutput::Store(_))),
            "{why:?}"
        );
        let InitiatorOutput::Send(rej) = &out[0] else {
            panic!()
        };
        assert_eq!(reject_reason(rej), Some(reason));
        assert!(matches!(
            out[1],
            InitiatorOutput::Close {
                how: PairClose::Failed,
                linger: true
            }
        ));
        assert_eq!(finished(&out).unwrap().unwrap_err(), why);
    }
}

#[test]
fn initiator_handles_reject_timeout_and_other_frames() {
    let p = pair_setup();
    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i_drain(&mut i);
    i.frame(
        T0,
        PairEnvelope {
            body: Some(pair_envelope::Body::Rej(PairReject { reason: 1 })),
        },
    );
    let f = finished(&i_drain(&mut i)).unwrap().unwrap_err();
    assert_eq!(
        f,
        PairFailure::Rejected {
            reason: Some(PairRejectReason::AuthFailed)
        }
    );
    assert!(f.suggest_fresh_code());

    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i_drain(&mut i);
    i.tick(T0 + 10_000);
    assert_eq!(
        finished(&i_drain(&mut i)).unwrap().unwrap_err(),
        PairFailure::Timeout
    );

    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i_drain(&mut i);
    i.frame(T0, done());
    assert_eq!(
        finished(&i_drain(&mut i)).unwrap().unwrap_err(),
        PairFailure::BadResponse
    );

    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i_drain(&mut i);
    i.closed(T0, Some(CloseCode::PairingFailed));
    let f = finished(&i_drain(&mut i)).unwrap().unwrap_err();
    assert_eq!(f, PairFailure::Rejected { reason: None });
    assert!(!f.suggest_fresh_code());
}

#[test]
fn initiator_dial_failures_and_wrong_key() {
    let p = pair_setup();
    for (err, want) in [
        (PairDialError::NoLocalAddress, PairFailure::NotOnNetwork),
        (PairDialError::WrongKey, PairFailure::WrongDevice),
        (PairDialError::Failed, PairFailure::Unreachable),
        (PairDialError::OwnKey, PairFailure::OwnLink),
    ] {
        let mut i = started(&p);
        i.dial_failed(T0, err);
        assert_eq!(finished(&i_drain(&mut i)).unwrap().unwrap_err(), want);
    }
    let mut i = started(&p);
    i.dialed(T0, ident(9).public_key(), e(7), r_addr());
    let out = i_drain(&mut i);
    assert!(
        !out.iter().any(|o| matches!(o, InitiatorOutput::Send(_))),
        "no request to a wrong key"
    );
    assert_eq!(
        finished(&out).unwrap().unwrap_err(),
        PairFailure::WrongDevice
    );
}

#[test]
fn initiator_store_failure_sends_no_pair_complete() {
    let p = pair_setup();
    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i.frame(T0, accept_msg(&p, &e(7), "r"));
    i_drain(&mut i);
    i.stored(T0, false);
    let out = i_drain(&mut i);
    assert!(!out.iter().any(|o| matches!(o, InitiatorOutput::Send(_))));
    assert_eq!(
        finished(&out).unwrap().unwrap_err(),
        PairFailure::StoreFailed
    );
}

#[test]
fn initiator_cancel() {
    let p = pair_setup();
    let mut i = started(&p);
    i.cancel(T0);
    assert_eq!(
        finished(&i_drain(&mut i)).unwrap().unwrap_err(),
        PairFailure::Cancelled
    );
    // After R was stored, cancel ends as an unconfirmed success.
    let mut i = started(&p);
    i.dialed(T0, p.r_id.public_key(), e(7), r_addr());
    i.frame(T0, accept_msg(&p, &e(7), "r"));
    i.stored(T0, true);
    i_drain(&mut i);
    i.cancel(T0);
    assert!(!finished(&i_drain(&mut i)).unwrap().unwrap().peer_confirmed);
}

// ---------------------------------------------------------------- both machines together

#[test]
fn responder_and_initiator_pair_in_memory() {
    let mut r = R::v1();
    let uri = r.r.open(T0, &[r_addr()]).unwrap().uri;
    r.drain();
    let i_id = ident(1);
    let mut i = Initiator::start(
        T0,
        uri.expose(),
        local(&i_id, "i", DeviceKind::Laptop, 3),
        PairingPolicy::default(),
    )
    .unwrap();
    i_drain(&mut i);
    let e1 = e(1);
    r.connect(T0, 1, &i_id, &e1, src(20));
    i.dialed(T0, r.id.public_key(), e1, r_addr());
    let mut r_store = None;
    let mut i_store = None;
    let mut result = None;
    // Shuttle frames until both finish.
    for _ in 0..10 {
        for o in i_drain(&mut i) {
            match o {
                InitiatorOutput::Send(m) => {
                    for ro in r.frame(T0, 1, m) {
                        match ro {
                            ResponderOutput::Send { msg, .. } => i.frame(T0, msg),
                            ResponderOutput::Store { peer, .. } => {
                                r_store = Some(peer);
                                r.r.stored(T0, 1, true);
                                for ro in r.drain() {
                                    if let ResponderOutput::Close {
                                        how: PairClose::Paired,
                                        ..
                                    } = ro
                                    {
                                        i.closed(T0, Some(CloseCode::Paired));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                InitiatorOutput::Store(peer) => {
                    i_store = Some(peer);
                    i.stored(T0, true);
                }
                InitiatorOutput::Event(InitiatorEvent::Finished(res)) => result = Some(res),
                _ => {}
            }
        }
    }
    let info = result.unwrap().unwrap();
    assert!(info.peer_confirmed);
    assert_eq!(r_store.unwrap().pk, i_id.public_key());
    assert_eq!(i_store.unwrap().pk, r.id.public_key());
}

// ---------------------------------------------------------------- re-pairing

#[test]
fn re_pairing_replaces_name_kind_disc_key_and_addresses_only() {
    let store = MemoryPeerStore::new();
    let pk = ident(1).public_key();
    let first = PeerPaired {
        pk,
        name: "old".into(),
        kind: DeviceKind::Phone,
        disc_key: DiscKey::from_bytes(&[1; 32]).unwrap(),
        addrs: vec![src(20)],
        unconfirmed: true,
    };
    store.store(&first).unwrap();
    store.set_setting(&pk.device_id(), "clip.text", "send");
    let second = PeerPaired {
        name: "new".into(),
        kind: DeviceKind::Tablet,
        disc_key: DiscKey::from_bytes(&[2; 32]).unwrap(),
        addrs: vec![src(21), src(22)],
        unconfirmed: false,
        ..first.clone()
    };
    store.store(&second).unwrap();
    let got = store.get(&pk.device_id()).unwrap();
    assert_eq!(got.pairing, second);
    assert_eq!(
        got.settings.get("clip.text").map(String::as_str),
        Some("send")
    );
    assert_eq!(store.len(), 1);
}

#[test]
fn debug_output_redacts_secrets_and_names() {
    let p = pair_setup();
    let i = started(&p);
    let d = format!("{i:?}");
    assert!(!d.contains(&p.uri.secret.to_b64url()));
    assert!(!d.contains("initiator"), "no names in Debug");
    let peer = PeerPaired {
        pk: p.r_id.public_key(),
        name: "secret-name".into(),
        kind: DeviceKind::Phone,
        disc_key: DiscKey::from_bytes(&[0x42; 32]).unwrap(),
        addrs: vec![],
        unconfirmed: true,
    };
    let d = format!("{peer:?}");
    assert!(!d.contains("secret-name"));
    assert!(!d.contains("42, 42"));
}

// ---------------------------------------------------------------- simulation

#[test]
fn sim_honest_pairing_succeeds() {
    let steps = [
        Step::Open,
        Step::Connect {
            client: 0,
            spliced: false,
        },
        Step::Deliver {
            conn: 0,
            to_r: true,
        },
        Step::Deliver {
            conn: 0,
            to_r: false,
        },
        Step::Deliver {
            conn: 0,
            to_r: true,
        },
    ];
    let sim = sim::run(PairingPolicy::default(), &steps);
    assert_eq!(sim.outcomes(), vec![(true, true)]);
}

#[test]
fn sim_spliced_and_attacker_connections_never_pair() {
    let steps = [
        Step::Open,
        Step::Connect {
            client: 0,
            spliced: true,
        },
        Step::Deliver {
            conn: 0,
            to_r: true,
        },
        Step::Deliver {
            conn: 0,
            to_r: false,
        },
        Step::Connect {
            client: 2,
            spliced: false,
        },
        Step::Deliver {
            conn: 1,
            to_r: true,
        },
        Step::Inject {
            conn: 1,
            to_r: false,
            frame: FrameSel::Accept {
                mac: MacSel::Replay,
                disc_len: 1,
            },
        },
        Step::Deliver {
            conn: 1,
            to_r: false,
        },
    ];
    let sim = sim::run(PairingPolicy::default(), &steps);
    assert_eq!(sim.outcomes(), vec![(false, false), (false, false)]);
}

fn arb_frame() -> impl Strategy<Value = FrameSel> {
    let mac = prop_oneof![
        any::<u8>().prop_map(MacSel::Random),
        Just(MacSel::WrongSecret),
        Just(MacSel::Replay),
        Just(MacSel::Short),
    ];
    let share = prop_oneof![
        any::<u8>().prop_map(ShareSel::Random),
        Just(ShareSel::Attacker),
        Just(ShareSel::Replay),
        Just(ShareSel::Short),
    ];
    let mac2 = mac.clone();
    prop_oneof![
        (any::<u32>(), mac.clone(), any::<u8>(), any::<u8>()).prop_map(
            |(v, mac, name_len, disc_len)| {
                FrameSel::Request {
                    v,
                    mac,
                    name_len,
                    disc_len,
                }
            }
        ),
        (mac, any::<u8>()).prop_map(|(mac, disc_len)| FrameSel::Accept { mac, disc_len }),
        (any::<u32>(), share.clone()).prop_map(|(v, share)| FrameSel::CodeRequest { v, share }),
        share.prop_map(FrameSel::Share),
        mac2.prop_map(FrameSel::Confirm),
        any::<u8>().prop_map(FrameSel::CodeComplete),
        Just(FrameSel::Complete),
        any::<i32>().prop_map(FrameSel::Reject),
        Just(FrameSel::Empty),
    ]
}

fn arb_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        2 => Just(Step::Open),
        3 => Just(Step::OpenCode),
        1 => Just(Step::Cancel),
        3 => (0u16..400).prop_map(Step::Advance),
        4 => (any::<u8>(), proptest::bool::weighted(0.15)).prop_map(|(client, spliced)| Step::Connect { client, spliced }),
        10 => (any::<u8>(), any::<bool>()).prop_map(|(conn, to_r)| Step::Deliver { conn, to_r }),
        4 => any::<u8>().prop_map(|conn| Step::Flush { conn }),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(conn, to_r)| Step::Drop { conn, to_r }),
        2 => (any::<u8>(), any::<bool>(), arb_frame()).prop_map(|(conn, to_r, frame)| Step::Inject { conn, to_r, frame }),
        1 => any::<u8>().prop_map(|conn| Step::Kill { conn }),
        1 => any::<u8>().prop_map(|conn| Step::CancelInitiator { conn }),
        1 => proptest::bool::weighted(0.2).prop_map(Step::StoreFails),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Random event sequences: no panic, and every invariant of `sim` holds (single-use `s`,
    /// at most one success per window, nothing stored without valid MACs on both sides,
    /// nothing identifying before the MAC check, at most two connections).
    #[test]
    fn random_sequences_keep_the_invariants(steps in proptest::collection::vec(arb_step(), 0..120)) {
        sim::run(PairingPolicy::default(), &steps);
    }

    /// Always with a code window first, so that most sequences get far into the PAKE.
    #[test]
    fn random_sequences_with_a_code(steps in proptest::collection::vec(arb_step(), 0..120)) {
        let mut all = vec![Step::OpenCode];
        all.extend(steps);
        sim::run(PairingPolicy { source_burst: 100, ..PairingPolicy::default() }, &all);
    }
}

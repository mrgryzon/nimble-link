// SPDX-License-Identifier: GPL-3.0-or-later
//! Pairing with an 8-digit code (02 §2.7): what counts as an attempt, and that nothing is given
//! away or stored before both sides proved they know the code.

use nibble_crypto::{CodeInitiator, CodeKeys, PairingCode, PublicKey, code_respond};
use nibble_proto::v1::{PairConfirm, PairShare};

use super::*;

const WRONG: &str = "99999999";

fn code(s: &str) -> PairingCode {
    PairingCode::parse(s).unwrap()
}

fn body(b: pair_envelope::Body) -> PairEnvelope {
    PairEnvelope { body: Some(b) }
}

fn code_req(share: &[u8]) -> PairEnvelope {
    body(pair_envelope::Body::Req(PairRequest {
        v: 2,
        share: share.to_vec(),
        ..Default::default()
    }))
}

fn share_msg(share: &[u8]) -> PairEnvelope {
    body(pair_envelope::Body::Share(PairShare {
        share: share.to_vec(),
    }))
}

fn confirm_msg(mac: &[u8]) -> PairEnvelope {
    body(pair_envelope::Body::Confirm(PairConfirm {
        mac: mac.to_vec(),
    }))
}

fn code_done(name: &str, dk: usize) -> PairEnvelope {
    body(pair_envelope::Body::Done(PairComplete {
        name: name.into(),
        kind: DeviceKind::Laptop as i32,
        disc_key: vec![0xBB; dk],
    }))
}

fn share_of(out: &[ResponderOutput]) -> Vec<u8> {
    match &sends(out)[..] {
        [
            PairEnvelope {
                body: Some(pair_envelope::Body::Share(s)),
            },
        ] => s.share.clone(),
        other => panic!("expected one PairShare, got {other:?}"),
    }
}

fn new_code(out: &[ResponderOutput]) -> Option<PairingCode> {
    out.iter().find_map(|o| match o {
        ResponderOutput::Event(ResponderEvent::NewCode { code, .. }) => Some(code.clone()),
        _ => None,
    })
}

impl R {
    fn open_code(&mut self, now: u64) -> PairingCode {
        let w = self.r.open_code(now).unwrap();
        assert_eq!(w.expires_at_ms, now + 120_000);
        self.drain();
        w.code
    }

    /// Connect and exchange shares with a guess of the code; returns what I knows then.
    fn exchange(&mut self, now: u64, conn: u64, i: &Identity, guess: &PairingCode) -> CodeKeys {
        let e = e(conn as u8);
        assert!(self.connect(now, conn, i, &e, src(conn as u8)).is_empty());
        let pake = CodeInitiator::start(guess, &e, &self.id.public_key(), &i.public_key());
        let out = self.frame(now, conn, code_req(pake.share()));
        assert_eq!(out.len(), 1, "a share and nothing else");
        pake.finish(&share_of(&out)).unwrap()
    }

    /// A full attempt with a guess.
    fn attempt(&mut self, now: u64, conn: u64, guess: &PairingCode) -> Vec<ResponderOutput> {
        let keys = self.exchange(now, conn, &ident(1), guess);
        self.frame(now, conn, confirm_msg(keys.mac_i().as_bytes()))
    }
}

// ---------------------------------------------------------------- responder

#[test]
fn the_right_code_pairs_and_nothing_is_stored_before_the_end() {
    let mut r = R::v1();
    let c = r.open_code(T0);
    let i = ident(1);
    let keys = r.exchange(T0, 1, &i, &c);
    let out = r.frame(T0 + 1, 1, confirm_msg(keys.mac_i().as_bytes()));
    let s = sends(&out);
    let [
        PairEnvelope {
            body: Some(pair_envelope::Body::Acc(acc)),
        },
    ] = &s[..]
    else {
        panic!("PairAccept expected, got {s:?}")
    };
    assert!(keys.verify_mac_r(&acc.mac));
    assert_eq!(acc.name, "responder");
    assert_eq!(acc.disc_key, vec![0xAA; 32]);
    let stores = |o: &[ResponderOutput]| {
        o.iter()
            .filter(|o| matches!(o, ResponderOutput::Store { .. }))
            .count()
    };
    assert_eq!(stores(&r.out), 0);
    let out = r.frame(T0 + 2, 1, code_done("initiator", 32));
    let ResponderOutput::Store { peer, .. } = &out[0] else {
        panic!("store expected")
    };
    assert_eq!(peer.pk, i.public_key(), "the key TLS authenticated");
    assert_eq!(peer.name, "initiator");
    assert_eq!(peer.kind, DeviceKind::Laptop);
    assert_eq!(peer.disc_key.as_bytes(), &[0xBB; 32]);
    assert_eq!(peer.addrs, vec![src(1)]);
    r.r.stored(T0 + 3, 1, true);
    let out = r.drain();
    assert_eq!(closes(&out), vec![(1, PairClose::Paired, false)]);
    assert_eq!(window_closed(&out), Some(WindowEnd::Paired));
}

#[test]
fn wrong_codes_are_counted_replace_the_code_and_lock_out() {
    let mut r = R::v1();
    let first = r.open_code(T0);
    let out = r.attempt(T0 + 1, 1, &code(WRONG));
    assert!(is_rejected_with(&out, PairRejectReason::AuthFailed));
    let second = new_code(&out).expect("a new code");
    assert_ne!(second, first);
    let expires = out.iter().find_map(|o| match o {
        ResponderOutput::Event(ResponderEvent::NewCode { expires_at_ms, .. }) => {
            Some(*expires_at_ms)
        }
        _ => None,
    });
    assert_eq!(expires, Some(T0 + 1 + 120_000));
    // The old code is dead, and using it is the second failure.
    let out = r.attempt(T0 + 2, 2, &first);
    assert!(is_rejected_with(&out, PairRejectReason::AuthFailed));
    let out = r.attempt(T0 + 3, 3, &code(WRONG));
    assert!(is_rejected_with(&out, PairRejectReason::AuthFailed));
    assert_eq!(new_code(&out), None);
    assert_eq!(window_closed(&out), Some(WindowEnd::Failures));
    let e = r.r.open_code(T0 + 4).unwrap_err();
    assert_eq!(
        e,
        OpenError::LockedOut {
            retry_in_ms: 29_999
        }
    );
    assert_eq!(
        e.to_string(),
        "too many wrong codes; wait 30 seconds, or use a QR code or link"
    );
    // A QR code or link has no such limit, and opening one does not lift the lockout.
    r.open(T0 + 5);
    r.r.cancel(T0 + 6);
    assert!(r.r.open_code(T0 + 6).is_err());
    r.drain();
    // The next lockout is twice as long.
    let now = T0 + 3 + 30_000;
    r.open_code(now);
    for n in 10..13 {
        r.attempt(now, n, &code(WRONG));
    }
    assert_eq!(
        r.r.open_code(now).unwrap_err(),
        OpenError::LockedOut {
            retry_in_ms: 60_000
        }
    );
    // A completed pairing resets it.
    let now = now + 60_000;
    let c = r.open_code(now);
    r.attempt(now, 20, &c);
    r.frame(now, 20, code_done("i", 32));
    r.r.stored(now, 20, true);
    r.drain();
    r.open_code(now);
    for n in 21..24 {
        r.attempt(now, n, &code(WRONG));
    }
    assert_eq!(
        r.r.open_code(now).unwrap_err(),
        OpenError::LockedOut {
            retry_in_ms: 30_000
        }
    );
}

#[test]
fn lockout_is_capped_at_15_minutes() {
    let mut r = R::v1();
    let (mut now, mut conn, mut last) = (T0, 0, 0);
    for _ in 0..10 {
        r.open_code(now);
        for _ in 0..3 {
            conn += 1;
            r.attempt(now, conn, &code(WRONG));
        }
        let OpenError::LockedOut { retry_in_ms } = r.r.open_code(now).unwrap_err() else {
            panic!()
        };
        assert!(retry_in_ms > last || retry_in_ms == 15 * 60_000);
        last = retry_in_ms;
        now += retry_in_ms;
    }
    assert_eq!(last, 15 * 60_000);
}

/// Every way to stop before R has checked a MAC: it is not a guess (nothing R sent depends on
/// the code in a testable way) and it costs the user no attempt.
#[test]
fn aborting_before_the_check_neither_counts_nor_helps() {
    let mut r = R::v1();
    let c = r.open_code(T0);
    let i = ident(1);
    let mut now = T0;
    let mut conn = 0;
    for how in 0..11 {
        conn += 1;
        now += 10_001; // also lets the step deadlines pass
        if now >= T0 + 120_000 {
            break;
        }
        let e = e(conn as u8);
        if how < 5 {
            r.connect(now, conn, &i, &e, src(conn as u8));
        }
        let out = match how {
            0 => {
                r.r.closed(now, conn);
                r.drain()
            }
            1 => {
                r.r.tick(now + 10_000);
                r.drain()
            }
            2 => r.frame(now, conn, PairEnvelope { body: None }),
            3 => r.frame(now, conn, code_req(&[0; 32])), // the identity
            4 => r.frame(now, conn, confirm_msg(&[0; 32])),
            _ => {
                r.exchange(now, conn, &i, &code(WRONG));
                match how {
                    5 => {
                        r.r.closed(now, conn);
                        r.drain()
                    }
                    6 => {
                        r.r.tick(now + 10_000);
                        r.drain()
                    }
                    7 => r.frame(now, conn, confirm_msg(&[0; 31])),
                    8 => r.frame(now, conn, code_done("x", 32)),
                    9 => r.frame(now, conn, code_req(&[1; 32])),
                    _ => r.frame(
                        now,
                        conn,
                        body(pair_envelope::Body::Rej(PairReject { reason: 1 })),
                    ),
                }
            }
        };
        assert_eq!(new_code(&out), None, "case {how}");
        assert_eq!(window_closed(&out), None, "case {how}");
        for m in sends(&out) {
            assert_eq!(
                reject_reason(m),
                Some(PairRejectReason::BadRequest),
                "case {how}"
            );
        }
        assert_eq!(r.r.connections(), 0, "case {how}");
    }
    assert_eq!(conn, 11);
    // The code still works, and it took no failure: two wrong ones do not close the window.
    let out = r.attempt(now, 50, &code(WRONG));
    let c2 = new_code(&out).unwrap();
    assert_ne!(c, c2);
    let out = r.attempt(now, 51, &code(WRONG));
    let c3 = new_code(&out).expect("only the second failure");
    let out = r.attempt(now, 52, &c3);
    assert!(matches!(
        sends(&out)[0].body,
        Some(pair_envelope::Body::Acc(_))
    ));
}

#[test]
fn a_wrong_code_ends_the_other_connections_for_that_code() {
    // Two run side by side: the second must not get a second guess at the same code, and must
    // not burn the new one either.
    for second_is_right in [false, true] {
        let mut r = R::v1();
        let c = r.open_code(T0);
        let guess = if second_is_right {
            c.clone()
        } else {
            code("11111111")
        };
        let k1 = r.exchange(T0, 1, &ident(1), &code(WRONG));
        let k2 = r.exchange(T0, 2, &ident(2), &guess);
        let out = r.frame(T0, 1, confirm_msg(k1.mac_i().as_bytes()));
        assert!(new_code(&out).is_some());
        assert!(closes(&out).contains(&(2, PairClose::Failed, false)));
        assert_eq!(refused(&out), Some(RefuseReason::CodeReplaced));
        let out = r.frame(T0, 2, confirm_msg(k2.mac_i().as_bytes()));
        assert!(out.is_empty(), "nothing for a closed connection: {out:?}");
    }
    // A connection that had not started yet was opened for the old code too.
    let mut r = R::v1();
    r.open_code(T0);
    r.connect(T0, 2, &ident(2), &e(2), src(2));
    let out = r.attempt(T0, 1, &code(WRONG));
    assert!(closes(&out).contains(&(2, PairClose::Failed, false)));
}

#[test]
fn two_initiators_at_once_only_one_pairs() {
    let mut r = R::v1();
    let c = r.open_code(T0);
    let k1 = r.exchange(T0, 1, &ident(1), &c);
    let k2 = r.exchange(T0, 2, &ident(2), &c);
    let out = r.connect(T0, 3, &ident(3), &e(3), src(3));
    assert_eq!(refused(&out), Some(RefuseReason::TooManyConnections));
    let out = r.frame(T0, 1, confirm_msg(k1.mac_i().as_bytes()));
    assert!(closes(&out).contains(&(2, PairClose::Failed, false)));
    assert!(
        r.frame(T0, 2, confirm_msg(k2.mac_i().as_bytes()))
            .is_empty()
    );
    let out = r.connect(T0, 4, &ident(4), &e(4), src(4));
    assert_eq!(refused(&out), Some(RefuseReason::Busy));
}

#[test]
fn a_window_has_one_method() {
    let i = ident(1);
    // Link request in a code window: not counted.
    let mut r = R::v1();
    r.open_code(T0);
    for n in 1..6 {
        r.connect(T0, n, &i, &e(1), src(n as u8));
        let out = r.frame(T0, n, req_with(vec![1; 32], 1, "x", 32));
        assert!(is_rejected_with(&out, PairRejectReason::UnsupportedVersion));
    }
    assert_eq!(r.r.window(), Some(1));
    // Code request in a link window, which is also what a device before v = 2 answers.
    let mut r = R::v1();
    r.open(T0);
    r.connect(T0, 1, &i, &e(1), src(1));
    let pake = CodeInitiator::start(
        &code(WRONG),
        &e(1),
        &r.id.public_key(),
        &ident(1).public_key(),
    );
    let out = r.frame(T0, 1, code_req(pake.share()));
    assert!(is_rejected_with(&out, PairRejectReason::UnsupportedVersion));
    // One replaces the other.
    r.r.open_code(T0 + 1).unwrap();
    assert_eq!(window_closed(&r.drain()), Some(WindowEnd::Replaced));
}

#[test]
fn a_code_expires_at_every_step() {
    let i = ident(1);
    let end = T0 + 120_000;
    // Before the request.
    let mut r = R::v1();
    let c = r.open_code(T0);
    r.connect(end - 1, 1, &i, &e(1), src(1));
    let pake = CodeInitiator::start(&c, &e(1), &r.id.public_key(), &i.public_key());
    let out = r.frame(end, 1, code_req(pake.share()));
    assert_eq!(window_closed(&out), Some(WindowEnd::Expired));
    assert!(sends(&out).is_empty());
    // Before the confirmation: the right code comes too late.
    let mut r = R::v1();
    let c = r.open_code(T0);
    let keys = r.exchange(end - 1, 1, &i, &c);
    let out = r.frame(end, 1, confirm_msg(keys.mac_i().as_bytes()));
    assert_eq!(window_closed(&out), Some(WindowEnd::Expired));
    assert!(sends(&out).is_empty());
    // After it: the accepted connection may finish.
    let mut r = R::v1();
    let c = r.open_code(T0);
    let keys = r.exchange(end - 1, 1, &i, &c);
    r.frame(end - 1, 1, confirm_msg(keys.mac_i().as_bytes()));
    r.r.tick(end + 5);
    let out = r.frame(end + 5, 1, code_done("i", 32));
    assert!(matches!(out[0], ResponderOutput::Store { .. }));
}

#[test]
fn an_incomplete_pairing_stores_nothing_and_ends_the_window() {
    for how in 0..5 {
        let mut r = R::v1();
        let c = r.open_code(T0);
        r.attempt(T0, 1, &c);
        let out = match how {
            0 => {
                r.r.closed(T0, 1);
                r.drain()
            }
            1 => {
                r.r.tick(T0 + 10_000);
                r.drain()
            }
            2 => r.frame(T0, 1, code_done("i", 31)),
            3 => r.frame(T0, 1, code_done(&"n".repeat(65), 32)),
            _ => r.frame(T0, 1, confirm_msg(&[0; 32])),
        };
        assert_eq!(window_closed(&out), Some(WindowEnd::Incomplete), "{how}");
        assert!(
            !r.out
                .iter()
                .any(|o| matches!(o, ResponderOutput::Store { .. })),
            "{how}"
        );
        assert!(r.r.open_code(T0).is_ok(), "no lockout: the code was right");
    }
}

/// A man in the middle with his own keys, or one who splices two connections: the exporter and
/// the keys differ, so the right code does not help.
#[test]
fn a_man_in_the_middle_fails_and_uses_up_the_code() {
    let mut r = R::v1();
    let c = r.open_code(T0);
    let (i, m) = (ident(1), ident(9));
    let r_pk = r.id.public_key();
    let cases: [(ChannelBinding, PublicKey, PublicKey); 3] = [
        (e(7), r_pk, i.public_key()), // I's own connection, to the attacker's relay
        (e(1), m.public_key(), i.public_key()), // I sees the attacker's key
        (e(1), r_pk, m.public_key()), // R sees the attacker's key
    ];
    for (n, (ei, pk_r, pk_i)) in cases.into_iter().enumerate() {
        let mut r = R::v1();
        r.open_code(T0);
        let pake = CodeInitiator::start(&c, &ei, &pk_r, &pk_i);
        r.connect(T0, 1, &i, &e(1), src(1));
        let out = r.frame(T0, 1, code_req(pake.share()));
        let keys = pake.finish(&share_of(&out)).unwrap();
        let out = r.frame(T0, 1, confirm_msg(keys.mac_i().as_bytes()));
        assert!(
            is_rejected_with(&out, PairRejectReason::AuthFailed),
            "case {n}"
        );
        assert!(new_code(&out).is_some(), "case {n}");
    }
}

#[test]
fn a_recorded_run_cannot_be_replayed() {
    let mut r = R::v1();
    let c = r.open_code(T0);
    let i = ident(1);
    let pake = CodeInitiator::start(&c, &e(1), &r.id.public_key(), &i.public_key());
    let share = *pake.share();
    r.connect(T0, 1, &i, &e(1), src(1));
    let out = r.frame(T0, 1, code_req(&share));
    let mac = pake.finish(&share_of(&out)).unwrap().mac_i();
    // The connection dies; the same bytes on a new one meet a new share of R.
    r.r.closed(T0, 1);
    r.connect(T0, 2, &i, &e(1), src(1));
    r.frame(T0, 2, code_req(&share));
    let out = r.frame(T0, 2, confirm_msg(mac.as_bytes()));
    assert!(is_rejected_with(&out, PairRejectReason::AuthFailed));
}

// ---------------------------------------------------------------- initiator

struct I {
    i: Initiator,
    id: Identity,
}

fn i_start(c: &PairingCode) -> I {
    let id = ident(1);
    let mut i = Initiator::start_code(
        T0,
        c.clone(),
        vec![r_addr(), "10.0.0.2:50000".parse().unwrap()],
        local(&id, "initiator", DeviceKind::Desktop, 0xCC),
        PairingPolicy::default(),
    );
    let out = i_drain(&mut i);
    assert!(matches!(&out[..], [InitiatorOutput::Dial { pk: None, addrs }] if addrs.len() == 2));
    I { i, id }
}

fn i_sends(out: &[InitiatorOutput]) -> Vec<&PairEnvelope> {
    out.iter()
        .filter_map(|o| match o {
            InitiatorOutput::Send(m) => Some(m),
            _ => None,
        })
        .collect()
}

/// I dialed; returns its share.
fn i_dialed(i: &mut I, r: &Identity) -> Vec<u8> {
    i.i.dialed(T0, r.public_key(), e(1), r_addr());
    let out = i_drain(&mut i.i);
    let s = i_sends(&out);
    let [
        PairEnvelope {
            body: Some(pair_envelope::Body::Req(req)),
        },
    ] = &s[..]
    else {
        panic!("{s:?}")
    };
    assert_eq!(req.v, 2);
    assert!(
        req.mac.is_empty() && req.name.is_empty() && req.kind == 0 && req.disc_key.is_empty(),
        "the request says nothing about us"
    );
    req.share.clone()
}

fn acc_msg(mac: &[u8], dk: usize) -> PairEnvelope {
    body(pair_envelope::Body::Acc(PairAccept {
        mac: mac.to_vec(),
        name: "responder".into(),
        kind: DeviceKind::Phone as i32,
        disc_key: vec![0xDD; dk],
    }))
}

#[test]
fn the_initiator_proves_first_and_stores_only_after_r_proved_itself() {
    let (c, r) = (code("12345678"), ident(0x52));
    let mut i = i_start(&c);
    let yi = i_dialed(&mut i, &r);
    let (yr, keys) = code_respond(&c, &e(1), &r.public_key(), &i.id.public_key(), &yi).unwrap();
    i.i.frame(T0, share_msg(&yr));
    let out = i_drain(&mut i.i);
    let s = i_sends(&out);
    let [
        PairEnvelope {
            body: Some(pair_envelope::Body::Confirm(m)),
        },
    ] = &s[..]
    else {
        panic!("{s:?}")
    };
    assert!(keys.verify_mac_i(&m.mac));
    assert_eq!(out.len(), 1, "nothing stored yet");
    i.i.frame(T0, acc_msg(keys.mac_r().as_bytes(), 32));
    let out = i_drain(&mut i.i);
    let peer = out
        .iter()
        .find_map(|o| match o {
            InitiatorOutput::Store(p) => Some(p),
            _ => None,
        })
        .expect("stored");
    assert_eq!(peer.pk, r.public_key());
    assert_eq!(peer.addrs, vec![r_addr()], "only where it answered");
    assert!(peer.unconfirmed);
    assert!(i_sends(&out).is_empty(), "PairComplete waits for the store");
    i.i.stored(T0, true);
    let out = i_drain(&mut i.i);
    let s = i_sends(&out);
    let [
        PairEnvelope {
            body: Some(pair_envelope::Body::Done(d)),
        },
    ] = &s[..]
    else {
        panic!("{s:?}")
    };
    assert_eq!(d.name, "initiator");
    assert_eq!(d.disc_key, vec![0xCC; 32]);
    i.i.closed(T0, Some(CloseCode::Paired));
    assert!(
        finished(&i_drain(&mut i.i))
            .unwrap()
            .unwrap()
            .peer_confirmed
    );
}

/// Whoever answers gets one message that depends on the code (`mac_I`), whatever it does then.
#[test]
fn the_initiator_never_trusts_or_retries() {
    let (c, r) = (code("12345678"), ident(0x52));
    let guess = code(WRONG);
    type Case<'a> = (&'a str, PairEnvelope, Option<PairEnvelope>, PairFailure);
    let bad_mac = acc_msg(&[7; 32], 32);
    let rej = |r: i32| body(pair_envelope::Body::Rej(PairReject { reason: r }));
    let some_share = CodeInitiator::start(&guess, &e(1), &r.public_key(), &ident(1).public_key());
    let ok = share_msg(some_share.share());
    let cases: Vec<Case<'_>> = vec![
        (
            "accept at once",
            bad_mac.clone(),
            None,
            PairFailure::BadResponse,
        ),
        (
            "no share",
            PairEnvelope { body: None },
            None,
            PairFailure::BadResponse,
        ),
        (
            "identity",
            share_msg(&[0; 32]),
            None,
            PairFailure::BadResponse,
        ),
        (
            "short share",
            share_msg(&[1; 31]),
            None,
            PairFailure::BadResponse,
        ),
        (
            "not a point",
            share_msg(&[0xff; 32]),
            None,
            PairFailure::BadResponse,
        ),
        ("old device", rej(2), None, PairFailure::CodeUnsupported),
        (
            "wrong mac_R",
            ok.clone(),
            Some(bad_mac),
            PairFailure::ResponderAuthFailed,
        ),
        (
            "short mac_R",
            ok.clone(),
            Some(acc_msg(&[7; 31], 32)),
            PairFailure::BadResponse,
        ),
        (
            "bad fields",
            ok.clone(),
            Some(acc_msg(&[7; 32], 31)),
            PairFailure::BadResponse,
        ),
        (
            "second share",
            ok.clone(),
            Some(ok.clone()),
            PairFailure::BadResponse,
        ),
        ("wrong code", ok, Some(rej(1)), PairFailure::WrongCode),
    ];
    for (what, first, second, want) in cases {
        let mut i = i_start(&c);
        i_dialed(&mut i, &r);
        i.i.frame(T0, first);
        let mut out = i_drain(&mut i.i);
        if let Some(m) = second {
            assert_eq!(finished(&out), None, "{what}");
            i.i.frame(T0, m);
            out.extend(i_drain(&mut i.i));
        }
        assert_eq!(finished(&out), Some(Err(want)), "{what}");
        assert!(i.i.is_finished(), "{what}");
        let confirms = i_sends(&out)
            .iter()
            .filter(|m| matches!(m.body, Some(pair_envelope::Body::Confirm(_))))
            .count();
        assert!(confirms <= 1, "{what}");
        assert!(
            !out.iter()
                .any(|o| matches!(o, InitiatorOutput::Store(_) | InitiatorOutput::Dial { .. })),
            "{what}"
        );
        // Nothing revives it.
        i.i.dialed(T0, r.public_key(), e(2), r_addr());
        assert!(i_drain(&mut i.i).is_empty(), "{what}");
    }
}

#[test]
fn the_initiator_refuses_its_own_share_and_its_own_key() {
    let (c, r) = (code("12345678"), ident(0x52));
    let mut i = i_start(&c);
    let yi = i_dialed(&mut i, &r);
    i.i.frame(T0, share_msg(&yi));
    let out = i_drain(&mut i.i);
    assert_eq!(finished(&out), Some(Err(PairFailure::BadResponse)));
    let mut i = i_start(&c);
    let own = i.id.public_key();
    i.i.dialed(T0, own, e(1), r_addr());
    let out = i_drain(&mut i.i);
    assert_eq!(finished(&out), Some(Err(PairFailure::OwnLink)));
    assert!(i_sends(&out).is_empty());
}

#[test]
fn initiator_timeouts_closes_and_cancel_with_a_code() {
    let (c, r) = (code("12345678"), ident(0x52));
    let yr = *CodeInitiator::start(&c, &e(1), &r.public_key(), &ident(1).public_key()).share();
    for after_share in [false, true] {
        for (how, want) in [
            (0, PairFailure::Timeout),
            (1, PairFailure::CodeGone),
            (2, PairFailure::ConnectionLost),
            (3, PairFailure::Cancelled),
        ] {
            let mut i = i_start(&c);
            i_dialed(&mut i, &r);
            if after_share {
                i.i.frame(T0, share_msg(&yr));
                i_drain(&mut i.i);
            }
            assert_eq!(i.i.next_deadline(), Some(T0 + 10_000));
            match how {
                0 => i.i.tick(T0 + 10_000),
                1 => i.i.closed(T0, Some(CloseCode::PairingFailed)),
                2 => i.i.closed(T0, None),
                _ => i.i.cancel(T0),
            }
            assert_eq!(finished(&i_drain(&mut i.i)), Some(Err(want)));
        }
    }
    assert!(PairFailure::WrongCode.suggest_fresh_code());
    assert!(PairFailure::CodeGone.suggest_fresh_code());
    assert!(!PairFailure::CodeUnsupported.suggest_fresh_code());
}

#[test]
fn debug_never_shows_a_code() {
    let mut r = R::v1();
    let w = r.r.open_code(T0).unwrap();
    let c = w.code.to_display();
    r.drain();
    let digits: String = c.chars().filter(|d| *d != ' ').collect();
    let out = r.attempt(T0, 1, &code(WRONG));
    let i = i_start(&w.code);
    for d in [
        format!("{w:?}"),
        format!("{:?}", r.r),
        format!("{out:?}"),
        format!("{:?}", i.i),
    ] {
        assert!(!d.contains(&**c) && !d.contains(&digits), "{d}");
        assert!(!d.contains("00000002") && !d.contains("0000 0002"), "{d}");
    }
}

// ---------------------------------------------------------------- simulation

fn flush(client: u8, conn: u8, spliced: bool) -> [Step; 2] {
    [Step::Connect { client, spliced }, Step::Flush { conn }]
}

#[test]
fn sim_pairs_with_the_code_and_not_without() {
    let mut steps = vec![Step::OpenCode];
    steps.extend(flush(2, 0, false)); // wrong code
    steps.extend(flush(0, 1, true)); // right code, spliced connection
    steps.extend(flush(1, 2, false)); // right code
    let sim = sim::run(PairingPolicy::default(), &steps);
    assert_eq!(
        sim.outcomes(),
        vec![(false, false), (false, false), (true, true)]
    );
}

#[test]
fn sim_frames_of_two_connections_cannot_be_mixed() {
    let inject = |conn, to_r, frame| Step::Inject { conn, to_r, frame };
    let deliver = |conn, to_r| Step::Deliver { conn, to_r };
    // R's share for connection 0 goes to connection 1's initiator.
    let steps = [
        Step::OpenCode,
        Step::Connect {
            client: 0,
            spliced: false,
        },
        Step::Connect {
            client: 1,
            spliced: false,
        },
        deliver(0, true),
        deliver(0, false),
        inject(1, false, FrameSel::Share(ShareSel::Replay)),
        deliver(1, false),
        deliver(1, true),
        Step::Flush { conn: 1 },
    ];
    let sim = sim::run(PairingPolicy::default(), &steps);
    assert!(sim.outcomes().iter().all(|o| *o == (false, false)));
}

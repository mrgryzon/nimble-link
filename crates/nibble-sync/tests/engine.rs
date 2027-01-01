// SPDX-License-Identifier: GPL-3.0-or-later
//! Engine behaviour: sending side (05 §5.7), receive flow through the engine (05 §5.5–5.6),
//! sensitive items (05 §5.8) and the direct-only rules.

mod common;

use common::{NOW, blake3_hash, dev, hash, offer, pull_offer, t};
use nibble_proto::v1::{AckStatus, ClipAck, ClipOffer, ClipRequest, ErrorCode, Sensitivity};
use nibble_proto::validate::EffectiveLimits;
use nibble_sync::engine::{Event, LocalClip, LocalSkip, NotOffered, Output};
use nibble_sync::policy::{COUNTER_RESERVE_BLOCK, TEXT_MIME};
use nibble_sync::{
    ClipItemId, Config, DeviceId, Engine, Hlc, PeerPolicy, PersistentState, RecvMode, SendMode,
    SessionCaps, Time,
};

type Hasher = fn(&str, &[u8]) -> [u8; 32];
type E = Engine<Hasher>;

const ME: u8 = 0xa0;
const B: u8 = 0x50;
const C: u8 = 0x70;

fn engine() -> E {
    Engine::new(
        Config::new(dev(ME)),
        blake3_hash as Hasher,
        PersistentState::default(),
    )
}

fn caps() -> SessionCaps {
    SessionCaps {
        send: true,
        recv: true,
        peer_accepts_sensitive: false,
        pull: true,
        image: Default::default(),
    }
}

fn connect(e: &mut E, peer: u8, at: Time) -> Vec<Output> {
    e.peer_connected(dev(peer), caps(), EffectiveLimits::default(), at)
}

fn offers(out: &[Output]) -> Vec<(DeviceId, ClipOffer)> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendOffer { peer, offer } => Some((*peer, offer.clone())),
            _ => None,
        })
        .collect()
}

fn acks(out: &[Output]) -> Vec<(ClipItemId, AckStatus)> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendAck { ack, .. } => Some((
                ClipItemId::from_wire(ack.id.as_ref()).unwrap(),
                AckStatus::try_from(ack.status).unwrap(),
            )),
            _ => None,
        })
        .collect()
}

fn ack_status(out: &[Output]) -> AckStatus {
    let a = acks(out);
    assert_eq!(a.len(), 1, "{out:?}");
    a[0].1
}

fn writes(out: &[Output]) -> usize {
    out.iter()
        .filter(|o| matches!(o, Output::WriteClipboard(_)))
        .count()
}

fn skipped(out: &[Output]) -> Option<LocalSkip> {
    out.iter().find_map(|o| match o {
        Output::Event(Event::LocalSkipped { reason }) => Some(*reason),
        _ => None,
    })
}

fn errors(out: &[Output]) -> Vec<ErrorCode> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendError { code, .. } => Some(*code),
            _ => None,
        })
        .collect()
}

fn ack(id: ClipItemId, s: AckStatus) -> ClipAck {
    ClipAck {
        id: Some(id.to_wire()),
        status: s as i32,
    }
}

fn hlc_at(mono: u64) -> Hlc {
    Hlc::new(NOW + mono, 0)
}

#[test]
fn local_copy_persists_counter_then_offers_own_origin() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    connect(&mut e, C, t(0));
    let out = e.local_clip(LocalClip::text("hi"), t(5));
    // Persist comes before the first offer.
    let persist = out
        .iter()
        .position(|o| matches!(o, Output::Persist(_)))
        .unwrap();
    let first_offer = out
        .iter()
        .position(|o| matches!(o, Output::SendOffer { .. }))
        .unwrap();
    assert!(persist < first_offer);
    let Output::Persist(p) = &out[persist] else {
        unreachable!()
    };
    assert_eq!(p.counter_reserved, COUNTER_RESERVE_BLOCK);
    let o = offers(&out);
    assert_eq!(o.len(), 2);
    for (_, offer) in &o {
        let id = ClipItemId::from_wire(offer.id.as_ref()).unwrap();
        assert_eq!(id.origin, dev(ME));
        assert_eq!(id.counter, 1);
        assert_eq!(offer.hlc, hlc_at(5).0);
        assert_eq!(offer.reps[0].mime, TEXT_MIME);
        assert_eq!(offer.reps[0].inline_data.as_deref(), Some(&b"hi"[..]));
        assert_eq!(offer.content_hash, hash(b"hi").0);
        assert_eq!(offer.ttl_seconds, 0);
        nibble_proto::validate::clip_offer(offer).unwrap();
    }
    // Next item: no new Persist inside the block.
    let out = e.local_clip(LocalClip::text("ho"), t(6));
    assert!(!out.iter().any(|o| matches!(o, Output::Persist(_))));
    assert_eq!(e.latest_own().unwrap().id().counter, 2);
}

#[test]
fn counter_continues_after_restart_beyond_reservation() {
    let persisted = PersistentState {
        counter_reserved: 1000,
        hlc: Hlc::new(NOW + 10_000, 3),
    };
    let mut e = Engine::new(Config::new(dev(ME)), blake3_hash as Hasher, persisted);
    let out = e.local_clip(LocalClip::text("a"), t(0));
    assert!(
        out.iter()
            .any(|o| matches!(o, Output::Persist(p) if p.counter_reserved == 2000))
    );
    let own = e.latest_own().unwrap();
    assert_eq!(own.id().counter, 1001);
    // HLC does not go back after a restart with a slower wall clock.
    assert!(own.hlc() > persisted.hlc);
}

#[test]
fn large_items_are_offered_for_pull_and_only_with_clip_pull() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    e.peer_connected(
        dev(C),
        SessionCaps {
            pull: false,
            ..caps()
        },
        EffectiveLimits::default(),
        t(0),
    );
    let big = vec![b'x'; 16 * 1024 + 1];
    let out = e.local_clip(LocalClip::text(big.clone()), t(1));
    let o = offers(&out);
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].0, dev(B));
    assert!(o[0].1.reps[0].inline_data.is_none());
    assert!(out.iter().any(|x| matches!(
        x,
        Output::Event(Event::NotOffered {
            reason: NotOffered::NeedsPull,
            ..
        })
    )));
    // Exactly 16 KiB is inline.
    let out = e.local_clip(LocalClip::text(vec![b'y'; 16 * 1024]), t(2));
    assert!(
        offers(&out)
            .iter()
            .all(|(_, o)| o.reps[0].inline_data.is_some())
    );
    // Above the peer's max_clip_bytes: not offered.
    e.peer_connected(
        dev(B),
        caps(),
        EffectiveLimits {
            max_clip_bytes: 1024,
            ..EffectiveLimits::default()
        },
        t(3),
    );
    let out = e.local_clip(LocalClip::text(vec![b'z'; 2000]), t(4));
    assert!(out.iter().any(|x| matches!(
        x,
        Output::Event(Event::NotOffered {
            reason: NotOffered::TooLarge,
            ..
        })
    )));
}

#[test]
fn local_exclusions() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let s = |e: &mut E, c: LocalClip| skipped(&e.local_clip(c, t(1)));
    assert_eq!(s(&mut e, LocalClip::text("")), Some(LocalSkip::Empty));
    let mut own = LocalClip::text("mine");
    own.own_write = true;
    assert_eq!(s(&mut e, own), Some(LocalSkip::OwnWrite));
    assert_eq!(
        s(&mut e, LocalClip::text(vec![0xff, 0x00])),
        Some(LocalSkip::NotText)
    );
    assert_eq!(
        s(&mut e, LocalClip::text("open NIBBLE://PAIR?v=1&pk=x")),
        Some(LocalSkip::PairingUri)
    );
    let mut sens = LocalClip::text("hunter2");
    sens.sensitivity = Sensitivity::Sensitive;
    assert_eq!(s(&mut e, sens), Some(LocalSkip::Sensitive));
    assert_eq!(
        s(&mut e, LocalClip::text(vec![b'a'; (1 << 20) + 1])),
        Some(LocalSkip::TooLarge {
            size: (1 << 20) + 1
        })
    );
    assert!(e.latest_own().is_none());
    // Echo of an applied item.
    let out = e.on_offer(dev(B), &offer(dev(B), 1, hlc_at(2), b"from b"), t(2));
    assert_eq!(writes(&out), 1);
    assert_eq!(s(&mut e, LocalClip::text("from b")), Some(LocalSkip::Echo));
    assert!(e.latest_own().is_none());
    // A different text is a new item.
    assert_eq!(s(&mut e, LocalClip::text("new")), None);
}

#[test]
fn received_items_are_never_offered() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let out = e.on_offer(dev(B), &offer(dev(B), 1, hlc_at(1), b"from b"), t(1));
    assert_eq!(ack_status(&out), AckStatus::Applied);
    assert!(offers(&out).is_empty());
    // A new peer connecting gets nothing: there is no own item.
    assert!(offers(&connect(&mut e, C, t(2))).is_empty());
    assert!(offers(&e.tick(t(3))).is_empty());
    // Own item first, then a received one: reconnecting peers get only the own item.
    e.local_clip(LocalClip::text("mine"), t(4));
    e.on_offer(dev(B), &offer(dev(B), 2, hlc_at(5), b"b again"), t(5));
    e.peer_disconnected(&dev(C));
    let o = offers(&connect(&mut e, C, t(6)));
    assert_eq!(o.len(), 1);
    assert_eq!(
        ClipItemId::from_wire(o[0].1.id.as_ref()).unwrap().origin,
        dev(ME)
    );
}

#[test]
fn offline_queue_rules() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    e.peer_disconnected(&dev(B));
    e.local_clip(LocalClip::text("while away"), t(1000));
    let id = e.latest_own().unwrap().id();
    // Reconnect within 10 min: offered.
    let o = offers(&connect(&mut e, B, t(1000 + 600_000)));
    assert_eq!(o.len(), 1);
    // Acked UNAVAILABLE or RATE_LIMITED: offered again next time.
    for s in [AckStatus::Unavailable, AckStatus::RateLimited] {
        e.on_ack(dev(B), &ack(id, s), t(1001));
        e.peer_disconnected(&dev(B));
        assert_eq!(offers(&connect(&mut e, B, t(1002))).len(), 1, "{s:?}");
    }
    // Any other final ack: not again.
    e.on_ack(dev(B), &ack(id, AckStatus::Stale), t(1003));
    e.peer_disconnected(&dev(B));
    assert!(offers(&connect(&mut e, B, t(1004))).is_empty());
    // Older than 10 min: not offered.
    e.peer_disconnected(&dev(B));
    e.local_clip(LocalClip::text("old"), t(2000));
    assert!(offers(&connect(&mut e, B, t(2000 + 600_001))).is_empty());
}

#[test]
fn sensitive_items_need_both_opt_ins_and_are_never_queued() {
    let mut e = engine();
    let pol = PeerPolicy {
        send_sensitive: true,
        ..PeerPolicy::default()
    };
    e.set_peer_policy(dev(B), pol);
    e.set_peer_policy(dev(C), pol);
    // B advertised sensitive=1, C did not.
    e.peer_connected(
        dev(B),
        SessionCaps {
            peer_accepts_sensitive: true,
            ..caps()
        },
        EffectiveLimits::default(),
        t(0),
    );
    connect(&mut e, C, t(0));
    let mut clip = LocalClip::text("hunter2");
    clip.sensitivity = Sensitivity::Sensitive;
    let out = e.local_clip(clip, t(1));
    let o = offers(&out);
    assert_eq!(o.len(), 1);
    assert_eq!(o[0].0, dev(B));
    assert_eq!(o[0].1.sensitivity, Sensitivity::Sensitive as i32);
    assert_eq!(o[0].1.ttl_seconds, 30);
    assert!(out.iter().any(|x| matches!(
        x,
        Output::Event(Event::NotOffered {
            reason: NotOffered::Sensitive,
            ..
        })
    )));
    // Never queued.
    e.peer_disconnected(&dev(B));
    assert!(
        offers(&e.peer_connected(
            dev(B),
            SessionCaps {
                peer_accepts_sensitive: true,
                ..caps()
            },
            EffectiveLimits::default(),
            t(2)
        ))
        .is_empty()
    );
}

#[test]
fn receiving_sensitive_items_and_ttl_clear() {
    let mut e = engine();
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            recv_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, B, t(0));
    let mut o = offer(dev(B), 1, hlc_at(1), b"secret");
    o.sensitivity = Sensitivity::UserMarked as i32;
    o.ttl_seconds = 0; // replaced by our 30 s
    let out = e.on_offer(dev(B), &o, t(1));
    let item = out
        .iter()
        .find_map(|x| match x {
            Output::WriteClipboard(i) => Some(i.clone()),
            _ => None,
        })
        .unwrap();
    assert!(item.sensitive);
    assert_eq!(item.ttl_seconds, 30);
    assert!(e.tick(t(30_000)).is_empty());
    let out = e.tick(t(30_001));
    assert!(matches!(
        out.as_slice(),
        [Output::ClearClipboard { id, hash: h }] if id.counter == 1 && *h == hash(b"secret")
    ));
    // A newer item before the TTL: no clear.
    let mut o = offer(dev(B), 2, hlc_at(40_000), b"secret2");
    o.sensitivity = 1;
    o.ttl_seconds = 5;
    e.on_offer(dev(B), &o, t(40_000));
    e.local_clip(LocalClip::text("newer"), t(41_000));
    assert!(e.tick(t(50_000)).is_empty());
    // Without opt-in: REJECTED_POLICY.
    e.set_peer_policy(dev(B), PeerPolicy::default());
    let mut o = offer(dev(B), 3, hlc_at(60_000), b"s3");
    o.sensitivity = 1;
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &o, t(60_000))),
        AckStatus::RejectedPolicy
    );
}

#[test]
fn same_content_is_written_again_only_without_a_clipboard_watch() {
    for watches_clipboard in [true, false] {
        let mut e = Engine::new(
            Config {
                watches_clipboard,
                ..Config::new(dev(ME))
            },
            blake3_hash as Hasher,
            PersistentState::default(),
        );
        connect(&mut e, B, t(0));
        let (expected, n) = if watches_clipboard {
            (AckStatus::Duplicate, 0)
        } else {
            (AckStatus::Applied, 1)
        };
        let small = offer(dev(B), 1, hlc_at(1), b"same");
        assert_eq!(writes(&e.on_offer(dev(B), &small, t(1))), 1);
        // A new item with the same content, inline.
        let out = e.on_offer(dev(B), &offer(dev(B), 2, hlc_at(2), b"same"), t(2));
        assert_eq!((ack_status(&out), writes(&out)), (expected, n));
        // The same item again is never written twice (check 4).
        let out = e.on_offer(dev(B), &offer(dev(B), 2, hlc_at(2), b"same"), t(3));
        assert_eq!((ack_status(&out), writes(&out)), (AckStatus::Duplicate, 0));
        // Pulled.
        let data = vec![b'p'; 20_000];
        for (counter, expected, n) in [(3, AckStatus::Applied, 1), (4, expected, n)] {
            let at = 10 * counter;
            let o = pull_offer(dev(B), counter, hlc_at(at), &data);
            let mut out = e.on_offer(dev(B), &o, t(at));
            if let Some(Output::SendRequest { request, .. }) = out.first() {
                let transfer_id = request.transfer_id;
                out = e.on_pull_result(dev(B), transfer_id, Some(data.clone()), t(at + 1));
            }
            assert_eq!((ack_status(&out), writes(&out)), (expected, n));
        }
        // After the TTL has cleared it.
        let mut o = offer(dev(B), 5, hlc_at(100), b"brief");
        o.ttl_seconds = 5;
        assert_eq!(writes(&e.on_offer(dev(B), &o, t(100))), 1);
        assert!(matches!(
            e.tick(t(5_100)).as_slice(),
            [Output::ClearClipboard { .. }]
        ));
        let mut o = offer(dev(B), 6, hlc_at(6_000), b"brief");
        o.ttl_seconds = 5;
        let out = e.on_offer(dev(B), &o, t(6_000));
        assert_eq!((ack_status(&out), writes(&out)), (expected, n));
        // Written again, its own TTL applies.
        assert_eq!(e.tick(t(11_000)).len(), n);
        // Sent from here, it is an echo only if we would have seen our own write.
        let out = e.local_clip(LocalClip::text("brief"), t(12_000));
        assert_eq!(offers(&out).is_empty(), watches_clipboard);
    }
}

#[test]
fn every_ack_status_through_the_engine() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let mut n = 0;
    let mut next = |data: &[u8], at: u64| {
        n += 1;
        offer(dev(B), n, hlc_at(at), data)
    };
    // APPLIED
    let o = next(b"one", 10);
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &o, t(10))),
        AckStatus::Applied
    );
    // DUPLICATE (seen)
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &o, t(11))),
        AckStatus::Duplicate
    );
    // DUPLICATE (same content, newer id): nothing written, becomes current
    let o2 = next(b"one", 12);
    let out = e.on_offer(dev(B), &o2, t(12));
    assert_eq!(ack_status(&out), AckStatus::Duplicate);
    assert_eq!(writes(&out), 0);
    assert_eq!(e.current().unwrap().id.counter, 2);
    // STALE
    let old = next(b"old", 5);
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &old, t(13))),
        AckStatus::Stale
    );
    // REJECTED_POLICY (foreign origin)
    let foreign = offer(dev(C), 1, hlc_at(14), b"forwarded");
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &foreign, t(14))),
        AckStatus::RejectedPolicy
    );
    // REJECTED_POLICY (reflection of our own item)
    let reflected = offer(dev(ME), 1, hlc_at(15), b"mine");
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &reflected, t(15))),
        AckStatus::RejectedPolicy
    );
    // TOO_LARGE
    let big = pull_offer(dev(B), 50, hlc_at(16), &vec![b'a'; (1 << 20) + 1]);
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &big, t(16))),
        AckStatus::TooLarge
    );
    // INVALID (bad inline hash)
    let mut bad = next(b"bad", 17);
    bad.reps[0].inline_data = Some(b"bax".to_vec());
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &bad, t(17))),
        AckStatus::Invalid
    );
    // INVALID is not added to the seen-set: the fixed offer is applied.
    bad.reps[0].inline_data = Some(b"bad".to_vec());
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &bad, t(18))),
        AckStatus::Applied
    );
    // UNAVAILABLE (pull failed)
    let p = pull_offer(dev(B), 60, hlc_at(19), b"pulled");
    let out = e.on_offer(dev(B), &p, t(19));
    let tid = match out.as_slice() {
        [Output::SendRequest { request, .. }] => request.transfer_id,
        other => panic!("{other:?}"),
    };
    let out = e.on_pull_result(dev(B), tid, None, t(20));
    assert_eq!(ack_status(&out), AckStatus::Unavailable);
    // RATE_LIMITED: burst 10 is used up within one instant.
    let mut statuses = Vec::new();
    for i in 0..12 {
        let o = offer(dev(B), 100 + i, hlc_at(21), b"burst");
        statuses.push(ack_status(&e.on_offer(dev(B), &o, t(21))));
    }
    assert_eq!(statuses[10], AckStatus::RateLimited);
    assert_eq!(statuses[11], AckStatus::RateLimited);
    // RATE_LIMITED ids are not in the seen-set.
    assert!(!e.seen().contains(&ClipItemId {
        origin: dev(B),
        counter: 110
    }));
}

#[test]
fn an_item_whose_pull_failed_is_offered_again_twice() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    assert_eq!(offers(&e.local_clip(LocalClip::text("old"), t(0))).len(), 1);
    let old = e.latest_own().unwrap().id();
    e.local_clip(LocalClip::text("new"), t(10));
    let id = e.latest_own().unwrap().id();
    // Of an older item: nobody wants it any more.
    e.on_ack(dev(B), &ack(old, AckStatus::Unavailable), t(20));
    assert!(offers(&e.tick(t(3000))).is_empty());
    for at in [4000, 6000] {
        e.on_ack(dev(B), &ack(id, AckStatus::Unavailable), t(at));
        assert!(offers(&e.tick(t(at + 999))).is_empty());
        let o = offers(&e.tick(t(at + 1000)));
        assert_eq!(o.len(), 1);
        assert_eq!(ClipItemId::from_wire(o[0].1.id.as_ref()).unwrap(), id);
    }
    // Not for ever.
    e.on_ack(dev(B), &ack(id, AckStatus::Unavailable), t(8000));
    assert!(offers(&e.tick(t(20_000))).is_empty());
    // A new item starts anew.
    e.local_clip(LocalClip::text("newer"), t(21_000));
    let id = e.latest_own().unwrap().id();
    e.on_ack(dev(B), &ack(id, AckStatus::Unavailable), t(21_001));
    assert_eq!(offers(&e.tick(t(22_001))).len(), 1);
}

/// SR4-04: "Send" is turned off, or the peer withdraws the capability, while a retry waits.
#[test]
fn a_refused_retry_is_reported_once() {
    let refusals = |e: &mut E, from: u64| -> usize {
        (from..from + 100_000)
            .step_by(250)
            .flat_map(|at| e.tick(t(at)))
            .filter(|o| matches!(o, Output::Event(Event::NotOffered { .. })))
            .count()
    };
    let off = PeerPolicy {
        send: SendMode::Never,
        ..PeerPolicy::default()
    };
    for by_policy in [true, false] {
        for status in [AckStatus::Unavailable, AckStatus::RateLimited] {
            let mut e = engine();
            connect(&mut e, B, t(0));
            e.local_clip(LocalClip::text("x"), t(0));
            let id = e.latest_own().unwrap().id();
            e.on_ack(dev(B), &ack(id, status), t(10));
            if by_policy {
                e.set_peer_policy(dev(B), off);
            } else {
                let caps = SessionCaps {
                    send: false,
                    ..caps()
                };
                e.update_session(dev(B), caps, EffectiveLimits::default());
            }
            assert_eq!(refusals(&mut e, 20), 1);
            // Allowed again by the peer: the waiting item goes out, once. After our own "never" it
            // does not.
            e.set_peer_policy(dev(B), PeerPolicy::default());
            e.update_session(dev(B), caps(), EffectiveLimits::default());
            assert_eq!(offers(&e.tick(t(200_000))).len(), usize::from(!by_policy));
            assert!(e.tick(t(210_000)).is_empty());
        }
    }
}

#[test]
fn bad_id_gets_bad_request_and_not_negotiated_without_clip_text() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let mut o = offer(dev(B), 1, hlc_at(1), b"x");
    o.id = None;
    let out = e.on_offer(dev(B), &o, t(1));
    assert_eq!(errors(&out), vec![ErrorCode::BadRequest]);
    assert!(acks(&out).is_empty());
    e.peer_connected(
        dev(C),
        SessionCaps::default(),
        EffectiveLimits::default(),
        t(2),
    );
    let out = e.on_offer(dev(C), &offer(dev(C), 1, hlc_at(2), b"x"), t(2));
    assert_eq!(errors(&out), vec![ErrorCode::NotNegotiated]);
}

#[test]
fn receive_direction_disabled() {
    let mut e = engine();
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            recv: RecvMode::Never,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, B, t(0));
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &offer(dev(B), 1, hlc_at(1), b"x"), t(1))),
        AckStatus::RejectedPolicy
    );
    // Effective direction: the peer may not send to us.
    e.peer_connected(
        dev(C),
        SessionCaps {
            recv: false,
            ..caps()
        },
        EffectiveLimits::default(),
        t(2),
    );
    assert_eq!(
        ack_status(&e.on_offer(dev(C), &offer(dev(C), 1, hlc_at(2), b"x"), t(2))),
        AckStatus::RejectedPolicy
    );
}

#[test]
fn clock_ahead_is_reported() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let o = offer(dev(B), 1, Hlc::new(NOW + 90_400, 0), b"x");
    let out = e.on_offer(dev(B), &o, t(0));
    assert_eq!(ack_status(&out), AckStatus::Invalid);
    assert!(out.iter().any(|x| matches!(
        x,
        Output::Event(Event::PeerClockAhead { peer, skew_secs: 90 }) if *peer == dev(B)
    )));
    // Not in the seen-set: accepted once our clock caught up.
    let out = e.on_offer(dev(B), &o, t(40_000));
    assert_eq!(ack_status(&out), AckStatus::Applied);
}

#[test]
fn applied_items_advance_our_hlc() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let fast = Hlc::new(NOW + 50_000, 7);
    e.on_offer(dev(B), &offer(dev(B), 1, fast, b"x"), t(0));
    e.local_clip(LocalClip::text("after"), t(1));
    let own = e.latest_own().unwrap().hlc();
    assert!(own > fast);
    assert_eq!(e.current().unwrap().stamp.origin, dev(ME));
}

#[test]
fn pull_flow_and_superseding() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let data = vec![b'p'; 20_000];
    let out = e.on_offer(dev(B), &pull_offer(dev(B), 1, hlc_at(1), &data), t(1));
    let Output::SendRequest { request, .. } = &out[0] else {
        panic!("{out:?}")
    };
    assert_eq!((request.offset, request.mime.as_str()), (0, TEXT_MIME));
    let t1 = request.transfer_id;
    // A newer offer from the same peer supersedes the pending pull.
    let out = e.on_offer(dev(B), &pull_offer(dev(B), 2, hlc_at(2), &data[1..]), t(2));
    assert!(
        out.iter()
            .any(|x| matches!(x, Output::CancelPull { transfer_id, .. } if *transfer_id == t1))
    );
    assert_eq!(acks(&out)[0].1, AckStatus::Unavailable);
    let t2 = out
        .iter()
        .find_map(|x| match x {
            Output::SendRequest { request, .. } => Some(request.transfer_id),
            _ => None,
        })
        .unwrap();
    assert!(t2 > t1);
    // A stale result for the cancelled pull is ignored.
    assert!(
        e.on_pull_result(dev(B), t1, Some(data.clone()), t(3))
            .is_empty()
    );
    // Wrong data: INVALID.
    let out = e.on_pull_result(dev(B), t2, Some(data.clone()), t(3));
    assert_eq!(ack_status(&out), AckStatus::Invalid);
    // Right data, but a newer item arrived during the pull: STALE (check 13).
    let out = e.on_offer(dev(B), &pull_offer(dev(B), 3, hlc_at(4), &data), t(4));
    let t3 = match &out[0] {
        Output::SendRequest { request, .. } => request.transfer_id,
        o => panic!("{o:?}"),
    };
    e.local_clip(LocalClip::text("newer local"), t(5));
    let out = e.on_pull_result(dev(B), t3, Some(data.clone()), t(6));
    assert_eq!(ack_status(&out), AckStatus::Stale);
    assert_eq!(writes(&out), 0);
    // Happy path.
    let out = e.on_offer(dev(B), &pull_offer(dev(B), 4, hlc_at(7), &data), t(7));
    let t4 = match &out[0] {
        Output::SendRequest { request, .. } => request.transfer_id,
        o => panic!("{o:?}"),
    };
    let out = e.on_pull_result(dev(B), t4, Some(data.clone()), t(8));
    assert_eq!(ack_status(&out), AckStatus::Applied);
    assert_eq!(writes(&out), 1);
    // Disconnect drops pending pulls without an ack.
    let out = e.on_offer(dev(B), &pull_offer(dev(B), 5, hlc_at(9), &data[2..]), t(9));
    let t5 = match &out[0] {
        Output::SendRequest { request, .. } => request.transfer_id,
        o => panic!("{o:?}"),
    };
    e.peer_disconnected(&dev(B));
    assert!(e.on_pull_result(dev(B), t5, None, t(10)).is_empty());
}

fn req(id: ClipItemId, transfer_id: u64) -> ClipRequest {
    ClipRequest {
        id: Some(id.to_wire()),
        mime: TEXT_MIME.into(),
        transfer_id,
        offset: 0,
    }
}

#[test]
fn serving_pulls() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let data = vec![b'q'; 20_000];
    e.local_clip(LocalClip::text(data.clone()), t(1));
    let id = e.latest_own().unwrap().id();
    let serve = |out: &[Output]| {
        out.iter()
            .any(|x| matches!(x, Output::ServePull { data: d, .. } if d.as_bytes() == data))
    };
    assert!(serve(&e.on_request(dev(B), &req(id, 1), t(2))));
    // transfer ids must increase
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 1), t(2))),
        vec![ErrorCode::BadRequest]
    );
    assert!(serve(&e.on_request(dev(B), &req(id, 2), t(2))));
    assert!(serve(&e.on_request(dev(B), &req(id, 3), t(2))));
    // at most 3 serves per session
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 4), t(2))),
        vec![ErrorCode::NotAvailable]
    );
    // wrong mime, unknown id
    let mut r = req(id, 5);
    r.mime = "text/html".into();
    assert_eq!(
        errors(&e.on_request(dev(B), &r, t(2))),
        vec![ErrorCode::NotAvailable]
    );
    let other = ClipItemId {
        origin: dev(B),
        counter: 1,
    };
    assert_eq!(
        errors(&e.on_request(dev(B), &req(other, 6), t(2))),
        vec![ErrorCode::NotAvailable]
    );
    // not offered on this session (C connected after the copy and was offered on connect,
    // so use a fresh peer that got no offer because sending is disabled)
    e.set_peer_policy(
        dev(C),
        PeerPolicy {
            send: SendMode::Never,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, C, t(3));
    assert_eq!(
        errors(&e.on_request(dev(C), &req(id, 1), t(3))),
        vec![ErrorCode::NotAvailable]
    );
    // a new session resets the serve count
    e.peer_disconnected(&dev(B));
    connect(&mut e, B, t(4));
    assert!(serve(&e.on_request(dev(B), &req(id, 1), t(5))));
    // older than 10 min: no longer served
    e.tick(t(1 + 600_001));
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 2), t(1 + 600_001))),
        vec![ErrorCode::NotAvailable]
    );
    // a newer own item replaces it
    e.local_clip(LocalClip::text(vec![b'r'; 20_000]), t(700_000));
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 3), t(700_000))),
        vec![ErrorCode::NotAvailable]
    );
}

#[test]
fn acks_for_unknown_ids_are_ignored() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    e.local_clip(LocalClip::text("x"), t(1));
    let id = e.latest_own().unwrap().id();
    let other = ClipItemId {
        origin: dev(ME),
        counter: 99,
    };
    for a in [
        ack(other, AckStatus::Applied),
        ack(id, AckStatus::Unspecified),
        ClipAck {
            id: Some(id.to_wire()),
            status: 42,
        },
    ] {
        let out = e.on_ack(dev(B), &a, t(2));
        assert!(matches!(
            out.as_slice(),
            [Output::Event(Event::AckIgnored { .. })]
        ));
    }
    let out = e.on_ack(dev(B), &ack(id, AckStatus::Applied), t(2));
    assert!(matches!(
        out.as_slice(),
        [Output::Event(Event::AckReceived { .. })]
    ));
}

#[test]
fn offers_wait_for_the_peers_rate_and_coalesce() {
    let mut e = engine();
    e.peer_connected(
        dev(B),
        caps(),
        EffectiveLimits {
            max_offer_burst: 1,
            max_offer_rate: 1,
            ..EffectiveLimits::default()
        },
        t(0),
    );
    assert_eq!(offers(&e.local_clip(LocalClip::text("1"), t(0))).len(), 1);
    assert!(offers(&e.local_clip(LocalClip::text("2"), t(10))).is_empty());
    assert!(offers(&e.local_clip(LocalClip::text("3"), t(20))).is_empty());
    assert!(offers(&e.tick(t(500))).is_empty());
    let o = offers(&e.tick(t(1000)));
    assert_eq!(o.len(), 1);
    assert_eq!(
        ClipItemId::from_wire(o[0].1.id.as_ref()).unwrap().counter,
        3
    );
    assert!(offers(&e.tick(t(5000))).is_empty());
    // RATE_LIMITED from the peer: re-offered once after the retry delay.
    let id = e.latest_own().unwrap().id();
    e.on_ack(dev(B), &ack(id, AckStatus::RateLimited), t(5000));
    assert!(offers(&e.tick(t(5500))).is_empty());
    assert_eq!(offers(&e.tick(t(6000))).len(), 1);
    assert!(offers(&e.tick(t(9000))).is_empty());
}

#[test]
fn debug_output_never_shows_content_or_hashes() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    let secret = "correct horse battery staple";
    let mut out = e.local_clip(LocalClip::text(secret), t(1));
    out.extend(e.on_offer(dev(B), &offer(dev(B), 1, hlc_at(2), b"other secret"), t(2)));
    let text = format!("{out:?} {e:?}");
    assert!(!text.contains("horse") && !text.contains("other secret"));
    let h = hash(secret.as_bytes()).0;
    let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
    assert!(!text.contains(&hex[..16]));
    assert!(!text.contains(&format!("{:?}", &h[..4])));
}

fn served(out: &[Output]) -> bool {
    out.iter().any(|o| matches!(o, Output::ServePull { .. }))
}

/// SR3-02: what may no longer be offered to a peer is not served to it either.
#[test]
fn no_pull_after_send_was_turned_off() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    e.local_clip(LocalClip::text(vec![b'q'; 20_000]), t(1));
    let id = e.latest_own().unwrap().id();
    assert!(served(&e.on_request(dev(B), &req(id, 1), t(2))));

    // The grant alone, before the session is updated.
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            send: SendMode::Never,
            ..PeerPolicy::default()
        },
    );
    let out = e.on_request(dev(B), &req(id, 2), t(3));
    assert!(!served(&out));
    assert_eq!(errors(&out), [ErrorCode::NotAvailable]);

    // The session direction alone.
    e.set_peer_policy(dev(B), PeerPolicy::default());
    let off = SessionCaps {
        send: false,
        ..caps()
    };
    e.update_session(dev(B), off, EffectiveLimits::default());
    let out = e.on_request(dev(B), &req(id, 3), t(4));
    assert_eq!(errors(&out), [ErrorCode::NotAvailable]);
}

/// SR3-02 for sensitive items: both opt-ins still have to hold.
#[test]
fn no_pull_after_send_passwords_was_turned_off() {
    let on = PeerPolicy {
        send_sensitive: true,
        ..PeerPolicy::default()
    };
    let accepts = SessionCaps {
        peer_accepts_sensitive: true,
        ..caps()
    };
    let mut e = engine();
    e.set_peer_policy(dev(B), on);
    e.peer_connected(dev(B), accepts, EffectiveLimits::default(), t(0));
    let mut c = LocalClip::text(vec![b's'; 20_000]);
    c.sensitivity = Sensitivity::Sensitive;
    assert_eq!(offers(&e.local_clip(c, t(1))).len(), 1);
    let id = e.latest_own().unwrap().id();
    assert!(served(&e.on_request(dev(B), &req(id, 1), t(2))));

    // Our opt-in.
    e.set_peer_policy(dev(B), PeerPolicy::default());
    let out = e.on_request(dev(B), &req(id, 2), t(3));
    assert!(!served(&out));
    assert_eq!(errors(&out), [ErrorCode::NotAvailable]);

    // The peer's opt-in.
    e.set_peer_policy(dev(B), on);
    e.update_session(dev(B), caps(), EffectiveLimits::default());
    let out = e.on_request(dev(B), &req(id, 3), t(4));
    assert_eq!(errors(&out), [ErrorCode::NotAvailable]);
}

/// SR3-03: a forgotten item is neither served, retried nor offered to a peer that connects.
#[test]
fn forgotten_own_item_stays_here() {
    let mut e = engine();
    connect(&mut e, B, t(0));
    e.local_clip(LocalClip::text(vec![b'q'; 20_000]), t(1));
    let id = e.latest_own().unwrap().id();
    // B asks to be offered again later.
    e.on_ack(dev(B), &ack(id, AckStatus::RateLimited), t(2));
    assert!(e.forget_own(false).is_empty());
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 1), t(3))),
        [ErrorCode::NotAvailable]
    );
    assert!(offers(&e.tick(t(10_000))).is_empty());
    assert!(offers(&connect(&mut e, C, t(10_001))).is_empty());
    // The next copy goes out as usual.
    let out = e.local_clip(LocalClip::text("next"), t(10_002));
    assert_eq!(offers(&out).len(), 2);
}

/// SR3-03: "sync passwords" off forgets a password and leaves a normal item.
#[test]
fn forgetting_only_sensitive_keeps_a_normal_item() {
    let mut e = engine();
    e.local_clip(LocalClip::text("normal"), t(0));
    e.forget_own(true);
    assert_eq!(offers(&connect(&mut e, B, t(1))).len(), 1);

    // A sensitive item is not queued for later; here it is offered and then pulled.
    let accepts = SessionCaps {
        peer_accepts_sensitive: true,
        ..caps()
    };
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            send_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    e.peer_connected(dev(B), accepts, EffectiveLimits::default(), t(2));
    let mut c = LocalClip::text(vec![b's'; 20_000]);
    c.sensitivity = Sensitivity::Sensitive;
    assert_eq!(offers(&e.local_clip(c, t(3))).len(), 1);
    let id = e.latest_own().unwrap().id();
    e.forget_own(true);
    assert_eq!(
        errors(&e.on_request(dev(B), &req(id, 1), t(4))),
        [ErrorCode::NotAvailable]
    );
}

/// SR3-04: without a clipboard watch, an own item does not show that the clipboard changed, so
/// the clear is always asked for. With a watch it does.
#[test]
fn ttl_clear_after_an_own_item_depends_on_the_clipboard_watch() {
    for watches_clipboard in [false, true] {
        let mut cfg = Config::new(dev(ME));
        cfg.watches_clipboard = watches_clipboard;
        let mut e: E = Engine::new(cfg, blake3_hash as Hasher, PersistentState::default());
        e.set_peer_policy(
            dev(B),
            PeerPolicy {
                recv_sensitive: true,
                ..PeerPolicy::default()
            },
        );
        connect(&mut e, B, t(0));
        let mut o = offer(dev(B), 1, hlc_at(1), b"secret");
        o.sensitivity = Sensitivity::Sensitive as i32;
        assert_eq!(writes(&e.on_offer(dev(B), &o, t(1))), 1);
        e.local_clip(LocalClip::text("shared from another app"), t(5_000));
        let cleared = e
            .tick(t(40_000))
            .iter()
            .any(|x| matches!(x, Output::ClearClipboard { .. }));
        assert_eq!(cleared, !watches_clipboard);
    }
}

/// SR3-04: a newer received item still cancels the old clear.
#[test]
fn a_newer_received_item_cancels_the_clear() {
    let mut cfg = Config::new(dev(ME));
    cfg.watches_clipboard = false;
    let mut e: E = Engine::new(cfg, blake3_hash as Hasher, PersistentState::default());
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            recv_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, B, t(0));
    let mut o = offer(dev(B), 1, hlc_at(1), b"secret");
    o.sensitivity = Sensitivity::Sensitive as i32;
    e.on_offer(dev(B), &o, t(1));
    let newer = offer(dev(B), 2, hlc_at(2), b"normal");
    assert_eq!(writes(&e.on_offer(dev(B), &newer, t(2))), 1);
    assert!(e.tick(t(40_000)).is_empty());
}

/// SR3-07: a pull that ends after "Receive" or "Receive passwords" was turned off is not
/// written.
#[test]
fn pull_result_checks_the_grants_again() {
    let on = PeerPolicy {
        recv_sensitive: true,
        ..PeerPolicy::default()
    };
    let recv_off = PeerPolicy {
        recv: RecvMode::Never,
        ..on
    };
    let passwords_off = PeerPolicy::default();
    let no_session_recv = SessionCaps {
        recv: false,
        ..caps()
    };
    for (sensitive, policy, session) in [
        (false, recv_off, caps()),
        (false, on, no_session_recv),
        (true, passwords_off, caps()),
    ] {
        let mut e = engine();
        e.set_peer_policy(dev(B), on);
        connect(&mut e, B, t(0));
        let data = vec![b'p'; 20_000];
        let mut o = pull_offer(dev(B), 1, hlc_at(1), &data);
        if sensitive {
            o.sensitivity = Sensitivity::Sensitive as i32;
        }
        let out = e.on_offer(dev(B), &o, t(1));
        let Some(Output::SendRequest { request, .. }) = out.first() else {
            panic!("{out:?}");
        };
        e.set_peer_policy(dev(B), policy);
        e.update_session(dev(B), session, EffectiveLimits::default());
        let out = e.on_pull_result(dev(B), request.transfer_id, Some(data), t(2));
        assert_eq!(writes(&out), 0);
        assert_eq!(ack_status(&out), AckStatus::RejectedPolicy);
        assert!(e.current().is_none());
    }
}

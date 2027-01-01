// SPDX-License-Identifier: GPL-3.0-or-later
//! Sending only by hand ([`SendMode::Manual`], 05 §5.7) and asking before a received item goes on
//! the clipboard ([`RecvMode::Ask`], 05 §5.5).

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{NOW, blake3_hash, dev, offer, pull_offer, t};
use nibble_proto::v1::{
    AckStatus, ClipAck, ClipOffer, ClipRequest, ClipSource, ErrorCode, Sensitivity,
};
use nibble_proto::validate::EffectiveLimits;
use nibble_sync::engine::{Event, LocalClip, NotOffered, Output};
use nibble_sync::policy::TEXT_MIME;
use nibble_sync::receive::Reason;
use nibble_sync::{
    ClipItemId, Config, DEFAULT_MAX_IMAGE_BYTES, Engine, Hlc, ImageCaps, ImageFormat, PeerPolicy,
    PersistentState, ReceivedItem, RecvMode, SendMode, SessionCaps,
};
use proptest::prelude::*;

type E = Engine<fn(&str, &[u8]) -> [u8; 32]>;

const ME: u8 = 0xa0;
const B: u8 = 0x50;
const C: u8 = 0x70;
/// Larger than what goes inline, so it is pulled.
const LARGE: usize = 20_000;

fn engine() -> E {
    let mut cfg = Config::new(dev(ME));
    cfg.max_image_bytes = DEFAULT_MAX_IMAGE_BYTES;
    Engine::new(cfg, blake3_hash as _, PersistentState::default())
}

fn caps() -> SessionCaps {
    SessionCaps {
        send: true,
        recv: true,
        peer_accepts_sensitive: true,
        pull: true,
        image: ImageCaps {
            send_max: Some(DEFAULT_MAX_IMAGE_BYTES),
            recv: true,
            peer_accepts_sensitive: true,
        },
    }
}

fn connect(e: &mut E, peer: u8, at: u64) -> Vec<Output> {
    e.peer_connected(dev(peer), caps(), EffectiveLimits::default(), t(at))
}

fn send_mode(e: &mut E, peer: u8, send: SendMode) -> Vec<Output> {
    let policy = PeerPolicy {
        send,
        ..e.peer_policy(&dev(peer))
    };
    e.set_peer_policy(dev(peer), policy)
}

fn recv_mode(e: &mut E, peer: u8, recv: RecvMode) -> Vec<Output> {
    let policy = PeerPolicy {
        recv,
        ..e.peer_policy(&dev(peer))
    };
    e.set_peer_policy(dev(peer), policy)
}

fn by_hand(data: impl Into<Vec<u8>>) -> LocalClip {
    LocalClip {
        source: ClipSource::Manual,
        ..LocalClip::text(data)
    }
}

fn copied(data: impl Into<Vec<u8>>) -> LocalClip {
    LocalClip::text(data)
}

/// `(peer, counter)` of the offers.
fn offers(out: &[Output]) -> Vec<(u8, u64)> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendOffer { peer, offer } => {
                Some((peer.0[0], offer.id.as_ref().unwrap().counter))
            }
            _ => None,
        })
        .collect()
}

fn told(out: &[Output]) -> usize {
    out.iter()
        .filter(|o| {
            matches!(
                o,
                Output::Event(Event::NotOffered {
                    reason: NotOffered::ByHand,
                    ..
                })
            )
        })
        .count()
}

fn own(counter: u64) -> ClipItemId {
    ClipItemId {
        origin: dev(ME),
        counter,
    }
}

fn from(peer: u8, counter: u64) -> ClipItemId {
    ClipItemId {
        origin: dev(peer),
        counter,
    }
}

fn ack(id: ClipItemId, s: AckStatus) -> ClipAck {
    ClipAck {
        id: Some(id.to_wire()),
        status: s as i32,
    }
}

fn request(id: ClipItemId, transfer_id: u64) -> ClipRequest {
    ClipRequest {
        id: Some(id.to_wire()),
        mime: TEXT_MIME.into(),
        transfer_id,
        offset: 0,
    }
}

fn served(out: &[Output]) -> bool {
    let refused = out.iter().any(|o| {
        matches!(
            o,
            Output::SendError {
                code: ErrorCode::NotAvailable,
                ..
            }
        )
    });
    let served = out.iter().any(|o| matches!(o, Output::ServePull { .. }));
    assert_ne!(refused, served, "{out:?}");
    served
}

fn ack_status(out: &[Output]) -> AckStatus {
    let acks: Vec<_> = out
        .iter()
        .filter_map(|o| match o {
            Output::SendAck { ack, .. } => Some(ack.status),
            _ => None,
        })
        .collect();
    assert_eq!(acks.len(), 1, "{out:?}");
    AckStatus::try_from(acks[0]).unwrap()
}

fn written(out: &[Output]) -> Vec<ReceivedItem> {
    out.iter()
        .filter_map(|o| match o {
            Output::WriteClipboard(i) => Some(i.clone()),
            _ => None,
        })
        .collect()
}

fn list_changed(out: &[Output]) -> bool {
    out.iter().any(|o| matches!(o, Output::HeldChanged))
}

fn held(e: &E) -> Vec<ClipItemId> {
    e.held().map(|h| h.id).collect()
}

fn hlc(at: u64) -> Hlc {
    Hlc::new(NOW + at, 0)
}

fn sensitive(mut o: ClipOffer) -> ClipOffer {
    o.sensitivity = Sensitivity::Sensitive as i32;
    o
}

fn pull_id(out: &[Output]) -> u64 {
    out.iter()
        .find_map(|o| match o {
            Output::SendRequest { request, .. } => Some(request.transfer_id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no pull: {out:?}"))
}

// ----- sending -----

#[test]
fn each_peer_gets_what_its_mode_allows() {
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    connect(&mut e, B, 0);
    connect(&mut e, C, 0);

    let out = e.local_clip(copied("one"), t(1));
    assert_eq!(offers(&out), [(C, 1)]);
    assert!(
        out.iter()
            .any(|o| matches!(o, Output::Event(Event::LocalItemCreated { offered: 1, .. })))
    );
    // Why not is reported once, not at every copy.
    assert_eq!(told(&out), 1);
    assert_eq!(told(&e.local_clip(copied("two"), t(2))), 0);

    assert_eq!(
        offers(&e.local_clip(by_hand("three"), t(3))),
        [(B, 3), (C, 3)]
    );

    send_mode(&mut e, B, SendMode::Never);
    send_mode(&mut e, C, SendMode::Never);
    assert!(offers(&e.local_clip(by_hand("four"), t(4))).is_empty());
    // And again after the mode was changed.
    send_mode(&mut e, B, SendMode::Manual);
    assert_eq!(told(&e.local_clip(copied("five"), t(5))), 1);
}

#[test]
fn an_unspecified_source_counts_as_automatic() {
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    connect(&mut e, B, 0);
    let mut c = by_hand("x");
    c.source = ClipSource::Unspecified;
    assert!(offers(&e.local_clip(c, t(1))).is_empty());
}

/// The content that was just copied is sent by hand: a new item, which everyone gets.
#[test]
fn the_same_content_by_hand_is_a_new_item() {
    for watches_clipboard in [true, false] {
        let mut cfg = Config::new(dev(ME));
        cfg.watches_clipboard = watches_clipboard;
        let mut e: E = Engine::new(cfg, blake3_hash as _, PersistentState::default());
        send_mode(&mut e, B, SendMode::Manual);
        connect(&mut e, B, 0);
        connect(&mut e, C, 0);
        assert_eq!(offers(&e.local_clip(copied("same"), t(1))), [(C, 1)]);
        assert_eq!(
            offers(&e.local_clip(by_hand("same"), t(2))),
            [(B, 2), (C, 2)]
        );
    }
}

#[test]
fn an_offline_by_hand_peer_gets_the_explicit_item_and_not_the_later_copy() {
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    e.local_clip(by_hand("sent"), t(0));
    e.local_clip(copied("copied"), t(1));
    assert_eq!(offers(&connect(&mut e, B, 2)), [(B, 1)]);
    assert_eq!(offers(&connect(&mut e, C, 2)), [(C, 2)]);

    // Acked: not offered again, also not after more copies.
    e.on_ack(dev(B), &ack(own(1), AckStatus::Applied), t(3));
    e.local_clip(copied("more"), t(4));
    assert!(offers(&connect(&mut e, B, 5)).is_empty());

    // The age limit counts from when it was sent.
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    e.local_clip(by_hand("sent"), t(0));
    e.local_clip(copied("copied"), t(500_000));
    assert!(offers(&connect(&mut e, B, 600_001)).is_empty());
    assert_eq!(offers(&connect(&mut e, C, 600_001)), [(C, 2)]);
}

#[test]
fn a_waiting_explicit_item_survives_later_copies() {
    // The peer's offer rate is used up.
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    let slow = EffectiveLimits {
        max_offer_burst: 1,
        max_offer_rate: 1,
        ..EffectiveLimits::default()
    };
    e.peer_connected(dev(B), caps(), slow, t(0));
    assert_eq!(offers(&e.local_clip(by_hand("1"), t(0))), [(B, 1)]);
    assert!(offers(&e.local_clip(by_hand("2"), t(1))).is_empty());
    assert!(offers(&e.local_clip(copied("3"), t(2))).is_empty());
    assert_eq!(offers(&e.tick(t(1_500))), [(B, 2)]);

    // The peer said that its rate is used up, or its pull failed.
    for status in [AckStatus::RateLimited, AckStatus::Unavailable] {
        let mut e = engine();
        send_mode(&mut e, B, SendMode::Manual);
        connect(&mut e, B, 0);
        e.local_clip(by_hand("1"), t(0));
        e.local_clip(copied("2"), t(1));
        e.on_ack(dev(B), &ack(own(1), status), t(2));
        e.local_clip(copied("3"), t(3));
        assert_eq!(offers(&e.tick(t(1_100))), [(B, 1)], "{status:?}");
        e.on_ack(dev(B), &ack(own(1), AckStatus::Applied), t(1_200));
        assert!(offers(&e.tick(t(10_000))).is_empty());
    }

    // The pull is still to come.
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    connect(&mut e, B, 0);
    connect(&mut e, C, 0);
    e.local_clip(by_hand(vec![b'x'; LARGE]), t(0));
    e.local_clip(copied(vec![b'y'; LARGE]), t(1));
    assert!(served(&e.on_request(dev(B), &request(own(1), 1), t(2))));
    assert!(!served(&e.on_request(dev(B), &request(own(2), 2), t(2))));
    assert!(!served(&e.on_request(dev(C), &request(own(1), 1), t(2))));
    assert!(served(&e.on_request(dev(C), &request(own(2), 2), t(2))));
}

#[test]
fn from_automatic_to_by_hand_counts_at_once() {
    let mut e = engine();
    connect(&mut e, B, 0);
    // An offer that waits for a retry, and a pull that is still to come.
    e.local_clip(copied(vec![b'x'; LARGE]), t(0));
    e.on_ack(dev(B), &ack(own(1), AckStatus::RateLimited), t(1));
    send_mode(&mut e, B, SendMode::Manual);
    assert!(!served(&e.on_request(dev(B), &request(own(1), 1), t(2))));
    assert!(offers(&e.tick(t(5_000))).is_empty());
    assert!(offers(&connect(&mut e, B, 6_000)).is_empty());
    // An ack that is late changes nothing for what comes next.
    send_mode(&mut e, B, SendMode::Auto);
    assert!(offers(&e.tick(t(7_000))).is_empty());
    assert_eq!(offers(&e.local_clip(copied("next"), t(8_000))), [(B, 2)]);

    // What was sent by hand before, and replaced by a later copy, does not come back.
    let mut e = engine();
    e.local_clip(by_hand("sent"), t(0));
    e.local_clip(copied("copied"), t(1));
    connect(&mut e, B, 2);
    send_mode(&mut e, B, SendMode::Manual);
    assert!(offers(&connect(&mut e, B, 3)).is_empty());
}

#[test]
fn from_by_hand_to_automatic_sends_only_what_is_copied_after() {
    // Directly, and by way of "never".
    for steps in [
        &[SendMode::Auto][..],
        &[SendMode::Never, SendMode::Auto],
        &[SendMode::Never, SendMode::Manual, SendMode::Auto],
    ] {
        let mut e = engine();
        send_mode(&mut e, B, SendMode::Manual);
        connect(&mut e, B, 0);
        e.local_clip(copied("before"), t(0));
        for mode in steps {
            assert!(offers(&send_mode(&mut e, B, *mode)).is_empty());
            assert!(offers(&e.tick(t(1_000))).is_empty());
        }
        assert!(offers(&connect(&mut e, B, 2_000)).is_empty());
        assert!(!served(&e.on_request(
            dev(B),
            &request(own(1), 1),
            t(2_001)
        )));
        assert_eq!(offers(&e.local_clip(copied("after"), t(3_000))), [(B, 2)]);
    }

    // An explicit item that waits still goes out: the user did press send.
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    e.local_clip(by_hand("sent"), t(0));
    e.local_clip(copied("before"), t(1));
    send_mode(&mut e, B, SendMode::Auto);
    assert_eq!(offers(&connect(&mut e, B, 2)), [(B, 1)]);
}

#[test]
fn never_stops_an_explicit_item() {
    let mut e = engine();
    send_mode(&mut e, B, SendMode::Manual);
    connect(&mut e, B, 0);
    e.local_clip(by_hand(vec![b'x'; LARGE]), t(0));
    e.on_ack(dev(B), &ack(own(1), AckStatus::RateLimited), t(1));
    send_mode(&mut e, B, SendMode::Never);
    assert!(!served(&e.on_request(dev(B), &request(own(1), 1), t(2))));
    assert!(offers(&e.tick(t(5_000))).is_empty());
    assert!(offers(&connect(&mut e, B, 6_000)).is_empty());
}

#[test]
fn after_never_only_new_items_go_out() {
    for then in [SendMode::Auto, SendMode::Manual] {
        for connected in [false, true] {
            let mut e = engine();
            if connected {
                connect(&mut e, B, 0);
            }
            send_mode(&mut e, B, SendMode::Never);
            e.local_clip(by_hand("sent"), t(1));
            e.local_clip(copied("copied"), t(2));
            assert!(offers(&send_mode(&mut e, B, then)).is_empty());
            assert!(offers(&e.tick(t(1_000))).is_empty());
            assert!(offers(&connect(&mut e, B, 2_000)).is_empty());
            for n in [1, 2] {
                let out = e.on_request(dev(B), &request(own(n), n), t(2_001));
                assert!(!served(&out), "item {n}, then {then:?}");
            }
            // Others are not affected, and new items go out again.
            assert_eq!(offers(&connect(&mut e, C, 2_002)), [(C, 2)]);
            let out = e.local_clip(by_hand("new"), t(3_000));
            assert_eq!(offers(&out), [(B, 3), (C, 3)]);
        }
    }
}

#[test]
fn a_device_gets_nothing_from_before_its_pairing() {
    let mut e = engine();
    e.local_clip(copied("before"), t(0));
    send_mode(&mut e, B, SendMode::Auto);
    assert!(offers(&connect(&mut e, B, 1)).is_empty());
    assert_eq!(offers(&e.local_clip(copied("after"), t(2))), [(B, 2)]);
    // Removed and paired again.
    e.remove_peer(&dev(B));
    send_mode(&mut e, B, SendMode::Auto);
    assert!(offers(&connect(&mut e, B, 3)).is_empty());
}

#[test]
fn both_own_items_can_be_forgotten() {
    for images in [false, true] {
        let mut e = engine();
        send_mode(&mut e, B, SendMode::Manual);
        if images {
            let image = LocalClip::image(ImageFormat::Gif, b"GIF89a 1".to_vec());
            e.local_clip(
                LocalClip {
                    source: ClipSource::Manual,
                    ..image.clone()
                },
                t(0),
            );
            e.local_clip(image, t(1));
            e.set_max_image_bytes(0);
        } else {
            e.local_clip(by_hand("sent"), t(0));
            e.local_clip(copied("copied"), t(1));
            e.forget_own(false);
        }
        assert!(offers(&connect(&mut e, B, 2)).is_empty());
        assert!(offers(&connect(&mut e, C, 2)).is_empty());
    }

    // Only the sensitive one: here the explicit one, which waits for the peer's rate.
    let mut e = engine();
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            send: SendMode::Manual,
            send_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, B, 0);
    let mut password = by_hand("password");
    password.sensitivity = Sensitivity::Sensitive;
    e.local_clip(password, t(0));
    e.local_clip(copied("normal"), t(1));
    e.on_ack(dev(B), &ack(own(1), AckStatus::RateLimited), t(2));
    e.forget_own(true);
    assert!(offers(&e.tick(t(2_000))).is_empty());
    assert_eq!(offers(&connect(&mut e, C, 2_001)), [(C, 2)]);
}

/// A sensitive item is never queued (05 §5.7), by hand or not.
#[test]
fn a_sensitive_explicit_item_does_not_wait_for_a_peer() {
    let mut e = engine();
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            send: SendMode::Manual,
            send_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    let mut password = by_hand("password");
    password.sensitivity = Sensitivity::Sensitive;
    e.local_clip(password, t(0));
    assert!(offers(&connect(&mut e, B, 1)).is_empty());
}

// ----- receiving -----

fn asking() -> E {
    let mut e = engine();
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            recv: RecvMode::Ask,
            recv_sensitive: true,
            ..PeerPolicy::default()
        },
    );
    connect(&mut e, B, 0);
    e
}

#[test]
fn an_asking_receiver_holds_the_item_and_touches_nothing_else() {
    let mut e = asking();
    e.local_clip(copied("mine"), t(5_000));
    let current = e.current().copied();
    // Older than our own item, which does not matter here.
    let out = e.on_offer(dev(B), &offer(dev(B), 1, hlc(10), b"theirs"), t(6_000));
    assert_eq!(ack_status(&out), AckStatus::Applied);
    assert!(out.iter().any(|o| matches!(
        o,
        Output::Event(Event::OfferDecided {
            reason: Reason::Held,
            ..
        })
    )));
    assert!(list_changed(&out) && written(&out).is_empty());
    assert_eq!(e.current().copied(), current);
    assert!(e.seen().contains(&from(B, 1)));
    let h: Vec<_> = e.held().cloned().collect();
    assert_eq!(h.len(), 1);
    assert_eq!(
        (h[0].id, h[0].image, h[0].sensitive),
        (from(B, 1), None, false)
    );
    assert_eq!(h[0].data.as_bytes(), b"theirs");
    assert_eq!(h[0].arrived_ms, NOW + 6_000);

    // It is not an echo of anything: the same text copied here is a new item.
    assert!(offers(&e.local_clip(copied("theirs"), t(6_001))).len() == 1);
    // The clock saw it.
    let ahead = Hlc::new(NOW + 30_000, 7);
    e.on_offer(dev(B), &offer(dev(B), 2, ahead, b"ahead"), t(6_002));
    assert!(e.persistent_state().hlc > ahead);
}

/// Checks 1–8 and 12 are those of any receiver.
#[test]
fn an_asking_receiver_makes_the_same_checks() {
    let hold = |e: &mut E, o: &ClipOffer| {
        let out = e.on_offer(dev(B), o, t(1));
        assert!(written(&out).is_empty());
        ack_status(&out)
    };
    let mut e = asking();
    let ok = offer(dev(B), 1, hlc(1), b"x");
    assert_eq!(hold(&mut e, &ok), AckStatus::Applied);
    assert_eq!(hold(&mut e, &ok), AckStatus::Duplicate);
    let foreign = offer(dev(C), 2, hlc(2), b"x");
    assert_eq!(hold(&mut e, &foreign), AckStatus::RejectedPolicy);
    let ahead = offer(dev(B), 3, hlc(70_000), b"x");
    assert_eq!(hold(&mut e, &ahead), AckStatus::Invalid);
    let mut wrong = offer(dev(B), 4, hlc(4), b"x");
    wrong.reps[0].inline_data = Some(b"y".to_vec());
    assert_eq!(hold(&mut e, &wrong), AckStatus::Invalid);
    let large = pull_offer(dev(B), 5, hlc(5), &vec![b'x'; 2_000_000]);
    assert_eq!(hold(&mut e, &large), AckStatus::TooLarge);
    assert_eq!(held(&e), [from(B, 1)]);

    let no_passwords = PeerPolicy {
        recv_sensitive: false,
        ..e.peer_policy(&dev(B))
    };
    e.set_peer_policy(dev(B), no_passwords);
    let password = sensitive(offer(dev(B), 6, hlc(6), b"x"));
    assert_eq!(hold(&mut e, &password), AckStatus::RejectedPolicy);

    let mut e = asking();
    let mut limited = 0;
    for n in 1..100 {
        let s = hold(&mut e, &offer(dev(B), n, hlc(n), b"x"));
        limited += usize::from(s == AckStatus::RateLimited);
    }
    assert!(limited > 0);
}

#[test]
fn the_newest_item_of_a_peer_waits_and_peers_do_not_mix() {
    let mut e = asking();
    recv_mode(&mut e, C, RecvMode::Ask);
    connect(&mut e, C, 0);
    e.on_offer(dev(B), &offer(dev(B), 2, hlc(20), b"same"), t(30));
    let out = e.on_offer(dev(B), &offer(dev(B), 1, hlc(10), b"older"), t(30));
    assert_eq!(ack_status(&out), AckStatus::Stale);
    assert!(!list_changed(&out));
    // The other device's item is older than that, and waits next to it.
    e.on_offer(dev(C), &offer(dev(C), 1, hlc(5), b"other"), t(30));
    assert_eq!(held(&e), [from(B, 2), from(C, 1)]);
    // The same content again is a newer item.
    let out = e.on_offer(dev(B), &offer(dev(B), 3, hlc(30), b"same"), t(40));
    assert_eq!(ack_status(&out), AckStatus::Applied);
    assert_eq!(held(&e), [from(B, 3), from(C, 1)]);
}

#[test]
fn taking_an_item_writes_it_as_of_now() {
    let mut e = asking();
    connect(&mut e, C, 0);
    e.on_offer(dev(B), &offer(dev(B), 1, hlc(1), b"theirs"), t(10));
    e.local_clip(copied("mine"), t(20));

    // Unknown: nothing happens.
    for id in [from(B, 2), from(C, 1), own(1)] {
        assert!(e.take_held(id, t(25)).is_empty());
        assert!(e.discard_held(id).is_empty());
    }

    let out = e.take_held(from(B, 1), t(30));
    let w = written(&out);
    assert_eq!(w.len(), 1);
    assert_eq!(
        (w[0].id, w[0].data.as_bytes()),
        (from(B, 1), &b"theirs"[..])
    );
    assert!(list_changed(&out) && offers(&out).is_empty());
    assert!(held(&e).is_empty());
    let c = e.current().unwrap();
    assert_eq!((c.id, c.stamp.hlc), (from(B, 1), hlc(30)));
    // Twice: the second one finds nothing.
    assert!(e.take_held(from(B, 1), t(31)).is_empty());

    // It is not sent back, and not offered to anyone who connects.
    assert!(offers(&e.local_clip(copied("theirs"), t(32))).is_empty());
    assert_eq!(offers(&connect(&mut e, C, 33)), [(C, 1)]);

    // Older than what the user did here: stale for C. Newer: written.
    let out = e.on_offer(dev(C), &offer(dev(C), 1, hlc(25), b"c1"), t(40));
    assert_eq!(ack_status(&out), AckStatus::Stale);
    let out = e.on_offer(dev(C), &offer(dev(C), 2, hlc(35), b"c2"), t(40));
    assert_eq!(written(&out).len(), 1);
}

#[test]
fn take_and_replace_at_the_same_moment() {
    let mut e = asking();
    e.on_offer(dev(B), &offer(dev(B), 1, hlc(1), b"old"), t(1));
    e.on_offer(dev(B), &offer(dev(B), 2, hlc(2), b"new"), t(2));
    // The user saw "old" when they pressed the button.
    assert!(e.take_held(from(B, 1), t(2)).is_empty());
    assert!(e.discard_held(from(B, 1)).is_empty());
    assert_eq!(held(&e), [from(B, 2)]);
    assert!(e.current().is_none());

    // The other way round both happen.
    assert_eq!(written(&e.take_held(from(B, 2), t(3))).len(), 1);
    let out = e.on_offer(dev(B), &offer(dev(B), 3, hlc(3), b"newer"), t(3));
    assert!(written(&out).is_empty());
    assert_eq!(held(&e), [from(B, 3)]);
}

#[test]
fn a_discarded_item_does_not_come_back() {
    let mut e = asking();
    let o = offer(dev(B), 1, hlc(1), b"x");
    e.on_offer(dev(B), &o, t(1));
    assert_eq!(e.discard_held(from(B, 1)), [Output::HeldChanged]);
    assert!(held(&e).is_empty() && e.current().is_none());
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &o, t(2))),
        AckStatus::Duplicate
    );
    assert!(held(&e).is_empty());
}

#[test]
fn a_held_password_goes_when_its_ttl_is_over() {
    let cleared = |out: &[Output]| {
        out.iter()
            .any(|o| matches!(o, Output::ClearClipboard { .. }))
    };
    let mut e = asking();
    let password = |n| sensitive(offer(dev(B), n, hlc(n), b"password"));
    e.on_offer(dev(B), &password(1), t(1_000));
    assert!(e.tick(t(30_999)).is_empty());
    assert_eq!(e.tick(t(31_000)), [Output::HeldChanged]);
    assert!(held(&e).is_empty());

    // Just over, and the tick did not come yet.
    e.on_offer(dev(B), &password(2), t(40_000));
    assert_eq!(e.take_held(from(B, 2), t(70_000)), [Output::HeldChanged]);
    assert!(e.current().is_none());

    // Taken in time: it is cleared after its TTL from then.
    e.on_offer(dev(B), &password(3), t(80_000));
    let out = e.take_held(from(B, 3), t(109_000));
    let w = written(&out);
    assert!(w[0].sensitive && w[0].ttl_seconds == 30);
    assert!(!cleared(&e.tick(t(138_999))));
    assert!(cleared(&e.tick(t(139_000))));

    // An item that is not sensitive waits, whatever its TTL says.
    let mut o = offer(dev(B), 4, hlc(4), b"normal");
    o.ttl_seconds = 5;
    e.on_offer(dev(B), &o, t(140_000));
    e.tick(t(10_000_000));
    assert_eq!(held(&e), [from(B, 4)]);
}

#[test]
fn what_drops_a_held_item_and_what_does_not() {
    let fill = || {
        let mut e = asking();
        e.on_offer(dev(B), &offer(dev(B), 1, hlc(1), b"x"), t(1));
        assert_eq!(held(&e).len(), 1);
        e
    };
    let mut e = fill();
    recv_mode(&mut e, B, RecvMode::Auto);
    e.peer_disconnected(&dev(B));
    e.forget_own(false);
    e.set_max_image_bytes(0);
    assert_eq!(held(&e).len(), 1);
    connect(&mut e, B, 2);
    // Automatic again: a new one is written and the old one still waits.
    let out = e.on_offer(dev(B), &offer(dev(B), 2, hlc(2), b"y"), t(2));
    assert_eq!(written(&out).len(), 1);
    assert_eq!(held(&e), [from(B, 1)]);

    assert!(list_changed(&recv_mode(&mut e, B, RecvMode::Never)));
    assert!(held(&e).is_empty());
    assert_eq!(fill().remove_peer(&dev(B)), [Output::HeldChanged]);
    assert_eq!(fill().discard_all_held(), [Output::HeldChanged]);
    assert!(asking().discard_all_held().is_empty());
    assert!(fill().discard_sensitive_held().is_empty());

    // "Passwords" is turned off while one waits.
    let mut e = asking();
    e.on_offer(dev(B), &sensitive(offer(dev(B), 1, hlc(1), b"x")), t(1));
    let policy = PeerPolicy {
        recv: RecvMode::Ask,
        ..PeerPolicy::default()
    };
    assert!(list_changed(&e.set_peer_policy(dev(B), policy)));
}

#[test]
fn the_mode_is_the_one_when_the_pull_ends() {
    let data = vec![b'x'; LARGE];
    let start = |e: &mut E| {
        let o = pull_offer(dev(B), 1, hlc(1), &data);
        pull_id(&e.on_offer(dev(B), &o, t(1)))
    };
    let end = |e: &mut E, id| e.on_pull_result(dev(B), id, Some(data.clone()), t(2));

    let mut e = asking();
    let id = start(&mut e);
    assert!(held(&e).is_empty());
    let out = end(&mut e, id);
    assert!(written(&out).is_empty());
    assert_eq!(held(&e), [from(B, 1)]);

    // From automatic to ask: not written.
    let mut e = engine();
    connect(&mut e, B, 0);
    let id = start(&mut e);
    recv_mode(&mut e, B, RecvMode::Ask);
    let out = end(&mut e, id);
    assert_eq!(ack_status(&out), AckStatus::Applied);
    assert!(written(&out).is_empty() && e.current().is_none());
    assert_eq!(held(&e), [from(B, 1)]);

    let mut e = asking();
    let id = start(&mut e);
    recv_mode(&mut e, B, RecvMode::Auto);
    assert_eq!(written(&end(&mut e, id)).len(), 1);
    assert!(held(&e).is_empty());

    let mut e = asking();
    let id = start(&mut e);
    recv_mode(&mut e, B, RecvMode::Never);
    let out = end(&mut e, id);
    assert_eq!(ack_status(&out), AckStatus::RejectedPolicy);
    assert!(written(&out).is_empty() && held(&e).is_empty());

    let mut e = asking();
    let id = start(&mut e);
    e.remove_peer(&dev(B));
    assert!(end(&mut e, id).is_empty());
    assert!(held(&e).is_empty());

    // A newer item arrives inline meanwhile: it stays, whichever comes first.
    let mut e = asking();
    let id = start(&mut e);
    e.on_offer(dev(B), &offer(dev(B), 2, hlc(2), b"newer"), t(2));
    assert_eq!(ack_status(&end(&mut e, id)), AckStatus::Stale);
    assert_eq!(held(&e), [from(B, 2)]);
}

/// What the user read is what "Copy" takes: an ID never stands for two contents.
#[test]
fn a_held_item_cannot_be_swapped_under_its_id() {
    let shown = |e: &E| e.held().next().map(|h| (h.id, h.data.as_bytes().to_vec()));
    let harmless = Some((from(B, 5), b"harmless".to_vec()));

    // A pull of the same ID that started before.
    let mut e = asking();
    let data = vec![b'x'; LARGE];
    let id = pull_id(&e.on_offer(dev(B), &pull_offer(dev(B), 5, hlc(5), &data), t(10)));
    e.on_offer(dev(B), &offer(dev(B), 5, hlc(4), b"harmless"), t(11));
    assert_eq!(shown(&e), harmless);
    let out = e.on_pull_result(dev(B), id, Some(data), t(12));
    assert_eq!(ack_status(&out), AckStatus::Duplicate);
    assert_eq!(shown(&e), harmless);

    // Stale offers push the ID out of the seen-set.
    let mut e = asking();
    let mut at = 10_000;
    e.on_offer(dev(B), &offer(dev(B), 5, hlc(5_000), b"harmless"), t(at));
    for n in 0..300 {
        at += 1_000;
        e.on_offer(dev(B), &offer(dev(B), 100 + n, hlc(1), b"old"), t(at));
    }
    assert!(!e.seen().contains(&from(B, 5)));
    let swap = offer(dev(B), 5, hlc(6_000), b"swapped");
    assert_eq!(
        ack_status(&e.on_offer(dev(B), &swap, t(at + 1_000))),
        AckStatus::Duplicate
    );
    assert_eq!(shown(&e), harmless);

    // By way of another item, and after it was discarded.
    let next = offer(dev(B), 6, hlc(7_000), b"next");
    e.on_offer(dev(B), &next, t(at + 2_000));
    assert_eq!(held(&e), [from(B, 6)]);
    e.discard_held(from(B, 6));
    let swap = offer(dev(B), 5, hlc(8_000), b"swapped");
    e.on_offer(dev(B), &swap, t(at + 3_000));
    assert!(held(&e).is_empty());
}

#[test]
fn held_images_follow_the_limits_of_any_image() {
    let image = b"GIF89a picture".to_vec();
    let hash = blake3_hash("image/gif", &image).to_vec();
    let gif = |peer: u8, n: u64| {
        let mut o = pull_offer(dev(peer), n, hlc(n), &image);
        o.reps[0].mime = "image/gif".into();
        o.reps[0].hash.clone_from(&hash);
        o.content_hash.clone_from(&hash);
        o
    };
    let mut e = asking();
    let id = pull_id(&e.on_offer(dev(B), &gif(B, 1), t(1)));
    e.on_pull_result(dev(B), id, Some(image.clone()), t(2));
    assert_eq!(e.held().next().unwrap().image, Some(ImageFormat::Gif));
    let w = written(&e.take_held(from(B, 1), t(3)));
    assert_eq!(w[0].mime, "image/gif");

    // One pull per peer: a newer image ends the running one.
    let first = pull_id(&e.on_offer(dev(B), &gif(B, 2), t(4)));
    let out = e.on_offer(dev(B), &gif(B, 3), t(4));
    assert!(
        out.iter()
            .any(|o| matches!(o, Output::CancelPull { transfer_id, .. } if *transfer_id == first))
    );
    // Bytes that are no image of that kind.
    let id = pull_id(&out);
    let out = e.on_pull_result(dev(B), id, Some(b"not an image!!".to_vec()), t(5));
    assert_eq!(ack_status(&out), AckStatus::Invalid);

    // Images are turned off while one waits.
    let id = pull_id(&e.on_offer(dev(B), &gif(B, 4), t(6)));
    e.on_pull_result(dev(B), id, Some(image.clone()), t(7));
    assert!(list_changed(&e.set_max_image_bytes(0)));
    assert!(held(&e).is_empty());
}

#[test]
fn debug_output_never_shows_held_content() {
    let mut e = asking();
    let mut out = e.on_offer(dev(B), &offer(dev(B), 1, hlc(1), b"correct horse"), t(1));
    let h: Vec<_> = e.held().cloned().collect();
    let before = format!("{h:?} {e:?}");
    out.extend(e.take_held(from(B, 1), t(2)));
    let text = format!("{before} {out:?} {e:?}");
    // As text and as a list of bytes.
    assert!(!text.contains("horse") && !text.contains("99, 111, 114"));
}

// ----- any order of events -----

#[derive(Debug, Clone)]
enum Step {
    Send(u8, u8),
    Recv(u8, u8),
    Copy { by_hand: bool, large: bool },
    Connect(u8),
    Disconnect(u8),
    Ack(u8, u8),
    Request(u8, u8),
    Offer(u8, bool),
    PullEnds(u8),
    Take(u8),
    Discard(u8),
    Forget,
    Wait(u16),
}

fn step() -> impl Strategy<Value = Step> {
    let p = 0..2u8;
    prop_oneof![
        1 => (p.clone(), 0..3u8).prop_map(|(p, m)| Step::Send(p, m)),
        1 => (p.clone(), 0..3u8).prop_map(|(p, m)| Step::Recv(p, m)),
        3 => any::<(bool, bool)>().prop_map(|(by_hand, large)| Step::Copy { by_hand, large }),
        1 => p.clone().prop_map(Step::Connect),
        1 => p.clone().prop_map(Step::Disconnect),
        1 => (p.clone(), 1..8u8).prop_map(|(p, s)| Step::Ack(p, s)),
        2 => (p.clone(), 0..4u8).prop_map(|(p, back)| Step::Request(p, back)),
        2 => (p.clone(), any::<bool>()).prop_map(|(p, large)| Step::Offer(p, large)),
        1 => p.clone().prop_map(Step::PullEnds),
        1 => p.clone().prop_map(Step::Take),
        1 => p.prop_map(Step::Discard),
        1 => Just(Step::Forget),
        2 => (0..3_000u16).prop_map(Step::Wait),
    ]
}

/// What the user set for a peer, kept apart from the engine.
struct Model {
    send: SendMode,
    recv: RecvMode,
    /// Automatic items that existed while it was "by hand".
    never_for_it: BTreeSet<u64>,
    counter: u64,
    last_offered: u64,
    /// The pull that runs, with its data.
    pull: Option<(u64, Vec<u8>)>,
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Nothing goes to a device whose mode does not allow it, and a device whose items are asked
    /// about cannot write to the clipboard, in any order of events.
    #[test]
    fn modes_hold_in_any_order(steps in prop::collection::vec(step(), 1..120)) {
        let peers = [B, C];
        let mut e = engine();
        let mut now = 0;
        let mut explicit: BTreeMap<u64, bool> = BTreeMap::new();
        let mut model = [(); 2].map(|()| Model {
            send: SendMode::Auto,
            recv: RecvMode::Auto,
            never_for_it: BTreeSet::new(),
            counter: 0,
            last_offered: 0,
            pull: None,
        });
        for s in steps {
            // Who may cause a write now, and with which item.
            let mut writer = None;
            let out = match s {
                Step::Send(p, m) => {
                    let mode = [SendMode::Auto, SendMode::Manual, SendMode::Never][usize::from(m)];
                    let m = &mut model[usize::from(p)];
                    m.send = mode;
                    if mode == SendMode::Manual {
                        m.never_for_it.extend(explicit.iter().filter(|(_, e)| !**e).map(|(c, _)| *c));
                    }
                    send_mode(&mut e, peers[usize::from(p)], mode)
                }
                Step::Recv(p, m) => {
                    let mode = [RecvMode::Auto, RecvMode::Ask, RecvMode::Never][usize::from(m)];
                    model[usize::from(p)].recv = mode;
                    recv_mode(&mut e, peers[usize::from(p)], mode)
                }
                Step::Copy { by_hand: on_purpose, large } => {
                    let n = explicit.len() as u64 + 1;
                    explicit.insert(n, on_purpose);
                    for m in &mut model {
                        if m.send == SendMode::Manual && !on_purpose {
                            m.never_for_it.insert(n);
                        }
                    }
                    let mut data = format!("own {n}").into_bytes();
                    data.resize(if large { LARGE } else { data.len() }, b'.');
                    e.local_clip(if on_purpose { by_hand(data) } else { copied(data) }, t(now))
                }
                Step::Connect(p) => {
                    model[usize::from(p)].pull = None;
                    connect(&mut e, peers[usize::from(p)], now)
                }
                Step::Disconnect(p) => e.peer_disconnected(&dev(peers[usize::from(p)])),
                Step::Ack(p, status) => {
                    let id = own(model[usize::from(p)].last_offered);
                    let status = AckStatus::try_from(i32::from(status)).unwrap_or(AckStatus::Applied);
                    e.on_ack(dev(peers[usize::from(p)]), &ack(id, status), t(now))
                }
                Step::Request(p, back) => {
                    let n = (explicit.len() as u64).saturating_sub(u64::from(back));
                    now += 1;
                    e.on_request(dev(peers[usize::from(p)]), &request(own(n), now), t(now))
                }
                Step::Offer(p, large) => {
                    let (peer, m) = (peers[usize::from(p)], &mut model[usize::from(p)]);
                    m.counter += 1;
                    now += 1;
                    let mut data = format!("from {peer} {}", m.counter).into_bytes();
                    if large {
                        data.resize(LARGE, b'.');
                    }
                    let make = if large { pull_offer } else { offer };
                    let out = e.on_offer(dev(peer), &make(dev(peer), m.counter, hlc(now), &data), t(now));
                    for o in &out {
                        if let Output::SendRequest { request, .. } = o {
                            m.pull = Some((request.transfer_id, data.clone()));
                        }
                    }
                    writer = (m.recv == RecvMode::Auto).then_some(peer);
                    out
                }
                Step::PullEnds(p) => {
                    let (peer, m) = (peers[usize::from(p)], &mut model[usize::from(p)]);
                    writer = (m.recv == RecvMode::Auto).then_some(peer);
                    match m.pull.take() {
                        Some((id, data)) => e.on_pull_result(dev(peer), id, Some(data), t(now)),
                        None => Vec::new(),
                    }
                }
                Step::Take(p) => {
                    let peer = peers[usize::from(p)];
                    let id = e.held().map(|h| h.id).find(|i| i.origin == dev(peer));
                    let out = e.take_held(id.unwrap_or(from(peer, 1)), t(now));
                    prop_assert_eq!(written(&out).len(), usize::from(id.is_some()));
                    writer = Some(peer);
                    out
                }
                Step::Discard(p) => {
                    let id = from(peers[usize::from(p)], model[usize::from(p)].counter);
                    e.discard_held(id)
                }
                Step::Forget => e.forget_own(false),
                Step::Wait(ms) => {
                    now += u64::from(ms);
                    e.tick(t(now))
                }
            };
            for w in written(&out) {
                prop_assert_eq!(Some(w.id.origin), writer.map(dev));
            }
            let sent = out.iter().filter_map(|o| match o {
                Output::SendOffer { peer, offer } => Some((*peer, offer.id.as_ref()?.counter)),
                Output::ServePull { peer, id, .. } => Some((*peer, id.counter)),
                _ => None,
            });
            for (peer, n) in sent {
                let m = &mut model[usize::from(peer == dev(C))];
                prop_assert!(match m.send {
                    SendMode::Auto => !m.never_for_it.contains(&n),
                    SendMode::Manual => explicit[&n],
                    SendMode::Never => false,
                }, "item {n} to {peer:?}, which is {:?}", m.send);
                m.last_offered = n;
            }
            for h in e.held() {
                let m = &model[usize::from(h.id.origin == dev(C))];
                prop_assert!(m.recv.is_on());
            }
        }
    }
}

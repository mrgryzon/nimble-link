// SPDX-License-Identifier: GPL-3.0-or-later
//! Images through the engine (05 §5.2, §5.5, §5.7).

mod common;

use common::{blake3_hash, dev, t};
use nibble_proto::v1::{AckStatus, ClipOffer, ClipRep, ClipRequest};
use nibble_proto::validate::EffectiveLimits;
use nibble_sync::engine::{Event, LocalClip, LocalSkip, NotOffered, Output};
use nibble_sync::policy::{ClipImageParams, ClipTextParams, TEXT_MIME};
use nibble_sync::{
    ClipItemId, Config, DEFAULT_MAX_IMAGE_BYTES, DeviceId, Engine, Hlc, ImageFormat, PeerPolicy,
    PersistentState, SessionCaps,
};

type E = Engine<fn(&str, &[u8]) -> [u8; 32]>;

const ME: u8 = 0xa0;
const B: u8 = 0x50;
const C: u8 = 0x70;
const D: u8 = 0x80;

fn engine() -> E {
    let mut cfg = Config::new(dev(ME));
    cfg.max_image_bytes = DEFAULT_MAX_IMAGE_BYTES;
    Engine::new(cfg, blake3_hash as _, PersistentState::default())
}

fn png(len: usize, fill: u8) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(len.max(v.len()), fill);
    v
}

fn image(len: usize) -> LocalClip {
    LocalClip::image(ImageFormat::Png, png(len, 1))
}

fn text_only() -> SessionCaps {
    let p = ClipTextParams {
        send: true,
        recv: true,
        sensitive: false,
    };
    SessionCaps::negotiate(Some(&p), Some(&p), true, true)
}

fn params(max: u64) -> ClipImageParams {
    ClipImageParams {
        dir: ClipTextParams {
            send: true,
            recv: true,
            sensitive: false,
        },
        max,
    }
}

fn caps() -> SessionCaps {
    let p = params(DEFAULT_MAX_IMAGE_BYTES);
    text_only().with_images(Some(&p), Some(&p))
}

fn connect(e: &mut E, peer: u8, caps: SessionCaps) {
    e.peer_connected(dev(peer), caps, EffectiveLimits::default(), t(0));
}

/// An image offer as `peer` sends it, without inline data.
fn offer(peer: u8, counter: u64, at: u64, data: &[u8]) -> ClipOffer {
    let h = blake3_hash("image/png", data).to_vec();
    ClipOffer {
        id: Some(nibble_proto::v1::ClipItemId {
            origin: dev(peer).0.to_vec(),
            counter,
        }),
        hlc: Hlc::new(common::NOW + at, 0).0,
        content_hash: h.clone(),
        reps: vec![ClipRep {
            mime: "image/png".into(),
            size: data.len() as u64,
            hash: h,
            inline_data: None,
        }],
        ..Default::default()
    }
}

fn request(out: &[Output]) -> ClipRequest {
    out.iter()
        .find_map(|o| match o {
            Output::SendRequest { request, .. } => Some(request.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no pull: {out:?}"))
}

fn acks(out: &[Output]) -> Vec<(DeviceId, u64, AckStatus)> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendAck { peer, ack } => Some((
                *peer,
                ClipItemId::from_wire(ack.id.as_ref()).unwrap().counter,
                AckStatus::try_from(ack.status).unwrap(),
            )),
            _ => None,
        })
        .collect()
}

fn cancels(out: &[Output]) -> Vec<(DeviceId, u64)> {
    out.iter()
        .filter_map(|o| match o {
            Output::CancelPull { peer, transfer_id } => Some((*peer, *transfer_id)),
            _ => None,
        })
        .collect()
}

fn offered_to(out: &[Output]) -> Vec<DeviceId> {
    out.iter()
        .filter_map(|o| match o {
            Output::SendOffer { peer, .. } => Some(*peer),
            _ => None,
        })
        .collect()
}

fn written(out: &[Output]) -> Option<(&str, &[u8])> {
    out.iter().find_map(|o| match o {
        Output::WriteClipboard(i) => Some((i.mime.as_str(), i.data.as_bytes())),
        _ => None,
    })
}

#[test]
fn an_image_is_offered_without_inline_data_and_served() {
    let mut e = engine();
    connect(&mut e, B, caps());
    // Small ones too: one path.
    let out = e.local_clip(image(100), t(1));
    assert_eq!(offered_to(&out), [dev(B)]);
    let Some(Output::SendOffer { offer, .. }) =
        out.iter().find(|o| matches!(o, Output::SendOffer { .. }))
    else {
        unreachable!()
    };
    nibble_proto::validate::clip_offer(offer).unwrap();
    assert_eq!(offer.reps.len(), 1);
    assert_eq!(offer.reps[0].mime, "image/png");
    assert_eq!(offer.reps[0].inline_data, None);
    assert_eq!(offer.content_hash, blake3_hash("image/png", &png(100, 1)));
    let id = e.latest_own().unwrap().id();
    let req = |mime: &str| ClipRequest {
        id: Some(id.to_wire()),
        mime: mime.into(),
        transfer_id: 1,
        offset: 0,
    };
    let out = e.on_request(dev(B), &req("image/png"), t(2));
    assert!(
        out.iter()
            .any(|o| matches!(o, Output::ServePull { data, .. } if data.as_bytes() == png(100, 1)))
    );
    // Not as another type.
    let out = e.on_request(dev(B), &req(TEXT_MIME), t(3));
    assert!(!out.iter().any(|o| matches!(o, Output::ServePull { .. })));
}

#[test]
fn a_text_only_peer_is_never_offered_an_image_and_may_not_offer_one() {
    // Both ways: we have images and the peer does not, and the other way round.
    let p = params(DEFAULT_MAX_IMAGE_BYTES);
    for c in [
        text_only().with_images(Some(&p), None),
        text_only().with_images(None, Some(&p)),
    ] {
        assert!(!c.clip_image());
        let mut e = engine();
        connect(&mut e, B, c);
        let out = e.local_clip(image(100), t(1));
        assert!(offered_to(&out).is_empty());
        assert!(out.iter().any(|o| matches!(
            o,
            Output::Event(Event::NotOffered {
                reason: NotOffered::NoImages,
                ..
            })
        )));
        let out = e.on_offer(dev(B), &offer(B, 1, 2, &png(100, 2)), t(2));
        assert!(!out.iter().any(|o| matches!(o, Output::SendRequest { .. })));
        // Text goes as before.
        let out = e.local_clip(LocalClip::text("t"), t(3));
        assert_eq!(offered_to(&out), [dev(B)]);
    }
}

#[test]
fn an_image_over_the_peers_max_is_not_offered() {
    let mut e = engine();
    let mine = params(DEFAULT_MAX_IMAGE_BYTES);
    connect(
        &mut e,
        B,
        text_only().with_images(Some(&mine), Some(&params(1000))),
    );
    connect(&mut e, C, caps());
    let out = e.local_clip(image(1001), t(1));
    assert_eq!(offered_to(&out), [dev(C)]);
    let out = e.local_clip(image(1000), t(2));
    assert_eq!(offered_to(&out).len(), 2);
}

#[test]
fn images_off_skips_local_copies_and_drops_the_kept_one() {
    let mut e = engine();
    connect(&mut e, B, caps());
    e.local_clip(image(100), t(1));
    e.set_max_image_bytes(0);
    let out = e.local_clip(image(101), t(2));
    assert!(offered_to(&out).is_empty());
    assert!(out.iter().any(|o| matches!(
        o,
        Output::Event(Event::LocalSkipped {
            reason: LocalSkip::ImagesOff
        })
    )));
}

#[test]
fn a_wrong_signature_is_not_sent_and_not_accepted() {
    let mut e = engine();
    connect(&mut e, B, caps());
    let out = e.local_clip(LocalClip::image(ImageFormat::Png, b"GIF89a".to_vec()), t(1));
    assert!(out.iter().any(|o| matches!(
        o,
        Output::Event(Event::LocalSkipped {
            reason: LocalSkip::NotImage
        })
    )));
    let data = b"<svg/>".to_vec();
    let req = request(&e.on_offer(dev(B), &offer(B, 1, 2, &data), t(2)));
    let out = e.on_pull_result(dev(B), req.transfer_id, Some(data), t(3));
    assert_eq!(acks(&out), [(dev(B), 1, AckStatus::Invalid)]);
    assert!(written(&out).is_none());
}

#[test]
fn a_newer_offer_cancels_the_running_pull() {
    let mut e = engine();
    connect(&mut e, B, caps());
    let first = request(&e.on_offer(dev(B), &offer(B, 1, 1, &png(100, 1)), t(1)));
    let out = e.on_offer(dev(B), &offer(B, 2, 2, &png(100, 2)), t(2));
    assert_eq!(cancels(&out), [(dev(B), first.transfer_id)]);
    assert_eq!(acks(&out), [(dev(B), 1, AckStatus::Unavailable)]);
    let second = request(&out);
    let out = e.on_pull_result(dev(B), second.transfer_id, Some(png(100, 2)), t(3));
    assert_eq!(written(&out), Some(("image/png", &png(100, 2)[..])));
    // Also a newer offer that needs no pull of its own (the current content again).
    let third = request(&e.on_offer(dev(B), &offer(B, 3, 4, &png(100, 3)), t(4)));
    let out = e.on_offer(dev(B), &offer(B, 4, 5, &png(100, 2)), t(5));
    assert_eq!(cancels(&out), [(dev(B), third.transfer_id)]);
}

/// A hostile peer set cannot make more than two image pulls run, nor two from one peer.
#[test]
fn at_most_one_image_pull_per_peer_and_two_in_all() {
    let mut e = engine();
    for p in [B, C, D] {
        connect(&mut e, p, caps());
    }
    let mut running = std::collections::BTreeMap::new();
    for i in 0..90u64 {
        let peer = [B, C, D][(i % 3) as usize];
        // Faster than the rate limit allows would be refused before anything else.
        let at = 1000 * (i + 1);
        let out = e.on_offer(
            dev(peer),
            &offer(peer, i + 1, at, &png(100, i as u8)),
            t(at),
        );
        for (p, _) in cancels(&out) {
            running.remove(&p);
        }
        for o in &out {
            if let Output::SendRequest { peer, .. } = o {
                running.insert(*peer, ());
            }
        }
        assert!(running.len() <= 2, "offer {i}: {running:?}");
    }
    assert_eq!(running.len(), 2);
}

#[test]
fn an_older_third_image_does_not_push_out_a_newer_one() {
    let mut e = engine();
    for p in [B, C, D] {
        connect(&mut e, p, caps());
    }
    e.on_offer(dev(B), &offer(B, 1, 20, &png(100, 1)), t(20));
    e.on_offer(dev(C), &offer(C, 1, 30, &png(100, 2)), t(30));
    let out = e.on_offer(dev(D), &offer(D, 1, 10, &png(100, 3)), t(40));
    assert!(cancels(&out).is_empty());
    assert_eq!(acks(&out), [(dev(D), 1, AckStatus::Unavailable)]);
}

#[test]
fn text_and_images_are_ordered_by_one_clock() {
    let mut e = engine();
    connect(&mut e, B, caps());
    // Text copied here while an older image is pulled: the image is stale.
    let req = request(&e.on_offer(dev(B), &offer(B, 1, 1, &png(100, 1)), t(1)));
    e.local_clip(LocalClip::text("newer"), t(5));
    let out = e.on_pull_result(dev(B), req.transfer_id, Some(png(100, 1)), t(6));
    assert_eq!(acks(&out), [(dev(B), 1, AckStatus::Stale)]);
    assert!(written(&out).is_none());
    // An image after text wins, and an older text after it is stale.
    let req = request(&e.on_offer(dev(B), &offer(B, 2, 10, &png(100, 2)), t(10)));
    let out = e.on_pull_result(dev(B), req.transfer_id, Some(png(100, 2)), t(11));
    assert!(written(&out).is_some());
    let old = common::offer(dev(B), 3, Hlc::new(common::NOW + 8, 0), b"old text");
    let out = e.on_offer(dev(B), &old, t(12));
    assert_eq!(acks(&out), [(dev(B), 3, AckStatus::Stale)]);
}

#[test]
fn a_sensitive_image_follows_the_password_grants() {
    let mut e = engine();
    connect(&mut e, B, caps());
    let mut clip = image(100);
    clip.sensitivity = nibble_proto::v1::Sensitivity::Sensitive;
    let out = e.local_clip(clip, t(1));
    assert!(offered_to(&out).is_empty());
    let mut o = offer(B, 1, 2, &png(100, 2));
    o.sensitivity = nibble_proto::v1::Sensitivity::Sensitive as i32;
    o.ttl_seconds = 30;
    let out = e.on_offer(dev(B), &o, t(2));
    assert_eq!(acks(&out), [(dev(B), 1, AckStatus::RejectedPolicy)]);
    e.set_peer_policy(
        dev(B),
        PeerPolicy {
            recv_sensitive: true,
            ..e.peer_policy(&dev(B))
        },
    );
    o.id.as_mut().unwrap().counter = 2;
    let req = request(&e.on_offer(dev(B), &o, t(3)));
    let out = e.on_pull_result(dev(B), req.transfer_id, Some(png(100, 2)), t(4));
    assert!(out.iter().any(
        |x| matches!(x, Output::WriteClipboard(i) if i.ttl_seconds == 30 && i.mime == "image/png")
    ));
}

#[test]
fn a_new_item_says_how_many_peers_it_is_offered_to() {
    let count = |out: &[Output]| {
        out.iter().find_map(|o| match o {
            Output::Event(Event::LocalItemCreated { offered, .. }) => Some(*offered),
            _ => None,
        })
    };
    let mut e = engine();
    assert_eq!(
        count(&e.local_clip(LocalClip::text("alone"), t(1))),
        Some(0)
    );
    connect(&mut e, B, caps());
    connect(&mut e, C, text_only());
    // The peer without images is connected, but does not get one.
    assert_eq!(count(&e.local_clip(image(100), t(2))), Some(1));
    assert_eq!(count(&e.local_clip(LocalClip::text("t"), t(3))), Some(2));
}

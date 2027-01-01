// SPDX-License-Identifier: GPL-3.0-or-later
//! One test per check of docs/protocol/05 §5.5, run against the pure decision functions, plus
//! the check order.

mod common;

use common::{NOW, blake3_hash, dev, hash, offer, pull_offer};
use nibble_proto::v1::{AckStatus, ClipOffer, ClipRep};
use nibble_proto::validate::{EffectiveLimits, OfferError};
use nibble_sync::receive::{
    Candidate, CurrentItem, OfferCheck, Reason, ReceiverView, Verdict, adds_to_seen, check_data,
    check_offer,
};
use nibble_sync::{ClipItemId, DeviceId, Hlc, SeenSet, Stamp};

const LOCAL: u8 = 0xa0;
const SENDER: u8 = 0x50;

struct Rx {
    current: Option<CurrentItem>,
    seen: SeenSet,
    rate_ok: bool,
    recv_allowed: bool,
    accept_sensitive: bool,
    limits: EffectiveLimits,
    max_image_bytes: u64,
}

impl Rx {
    fn new() -> Self {
        Self {
            current: None,
            seen: SeenSet::new(),
            rate_ok: true,
            recv_allowed: true,
            accept_sensitive: false,
            limits: EffectiveLimits::default(),
            max_image_bytes: 0,
        }
    }

    fn check(&self, o: &ClipOffer) -> OfferCheck {
        let view = ReceiverView {
            local: dev(LOCAL),
            sender: dev(SENDER),
            wall_ms: NOW,
            current: self.current.as_ref(),
            seen: &self.seen,
            rate_ok: self.rate_ok,
            recv_allowed: self.recv_allowed,
            accept_sensitive: self.accept_sensitive,
            limits: self.limits,
            image_recv_allowed: self.max_image_bytes > 0,
            max_image_bytes: self.max_image_bytes,
        };
        check_offer(&view, o, &blake3_hash)
    }

    fn status(&self, o: &ClipOffer) -> (AckStatus, Reason) {
        match self.check(o) {
            OfferCheck::Final(Verdict { status, reason }) => (status, reason),
            other => panic!("expected a final verdict, got {other:?}"),
        }
    }
}

fn hlc(ms_from_now: i64) -> Hlc {
    Hlc::new(NOW.checked_add_signed(ms_from_now).unwrap(), 0)
}

fn good() -> ClipOffer {
    offer(dev(SENDER), 7, hlc(0), b"hello")
}

fn current(h: Hlc, origin: DeviceId, data: &[u8]) -> CurrentItem {
    CurrentItem {
        id: ClipItemId { origin, counter: 1 },
        stamp: Stamp { hlc: h, origin },
        hash: hash(data),
    }
}

fn id(o: &ClipOffer) -> ClipItemId {
    ClipItemId::from_wire(o.id.as_ref()).unwrap()
}

#[test]
fn passes_all_checks() {
    match Rx::new().check(&good()) {
        OfferCheck::NeedData(c) => {
            assert_eq!(c.id, id(&good()));
            assert!(c.inline.is_some());
            let v = check_data(&c, b"hello", None, &blake3_hash);
            assert_eq!((v.status, v.reason), (AckStatus::Applied, Reason::Applied));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn check_1_rate_limited_comes_first() {
    let mut rx = Rx::new();
    rx.rate_ok = false;
    let mut o = good();
    o.hlc = 0; // also invalid: rate is checked first
    assert_eq!(rx.status(&o), (AckStatus::RateLimited, Reason::RateLimited));
}

#[test]
fn check_2_structural() {
    let rx = Rx::new();
    let mut o = good();
    o.hlc = 0;
    assert_eq!(
        rx.status(&o),
        (AckStatus::Invalid, Reason::Malformed(OfferError::ZeroHlc))
    );
    // invalid id: Error{BAD_REQUEST}, not an ack
    let mut o = good();
    o.id = None;
    assert!(matches!(rx.check(&o), OfferCheck::BadRequest(_)));
    // non-canonical MIME
    let mut o = good();
    o.reps[0].mime = "text/plain;charset=UTF-8".into();
    assert_eq!(
        rx.status(&o),
        (AckStatus::Invalid, Reason::NonCanonicalMime)
    );
    // inline above our max_inline_bytes
    let big = vec![b'a'; 2000];
    let mut rx2 = Rx::new();
    rx2.limits.max_inline_bytes = 1024;
    assert_eq!(
        rx2.status(&offer(dev(SENDER), 1, hlc(0), &big)),
        (AckStatus::Invalid, Reason::InlineTooLarge)
    );
    // inline hash mismatch
    let mut o = good();
    o.reps[0].inline_data = Some(b"hellp".to_vec());
    assert_eq!(
        rx.status(&o),
        (AckStatus::Invalid, Reason::InlineHashMismatch)
    );
    // no text rep: REJECTED_POLICY
    let mut o = good();
    o.reps[0].mime = "text/html".into();
    assert_eq!(
        rx.status(&o),
        (AckStatus::RejectedPolicy, Reason::NoUsableRep)
    );
    // a second, non-selected rep is ignored
    let mut o = good();
    o.reps.push(ClipRep {
        mime: "text/html".into(),
        size: 1,
        hash: vec![9; 32],
        inline_data: None,
    });
    assert!(matches!(rx.check(&o), OfferCheck::NeedData(_)));
    // structural before origin
    let mut o = offer(dev(0x33), 1, hlc(0), b"x");
    o.content_hash = vec![0; 32];
    assert_eq!(
        rx.status(&o),
        (
            AckStatus::Invalid,
            Reason::Malformed(OfferError::ContentHashMismatch)
        )
    );
}

#[test]
fn check_3_foreign_origin_and_reflection() {
    let rx = Rx::new();
    let o = offer(dev(0x33), 1, hlc(0), b"x");
    assert_eq!(
        rx.status(&o),
        (AckStatus::RejectedPolicy, Reason::ForeignOrigin)
    );
    let o = offer(dev(LOCAL), 1, hlc(0), b"x");
    assert_eq!(
        rx.status(&o),
        (AckStatus::RejectedPolicy, Reason::Reflected)
    );
    // origin before seen
    let mut rx = Rx::new();
    let o = offer(dev(0x33), 1, hlc(0), b"x");
    rx.seen.insert(id(&o));
    assert_eq!(rx.status(&o).0, AckStatus::RejectedPolicy);
}

#[test]
fn check_4_seen() {
    let mut rx = Rx::new();
    rx.seen.insert(id(&good()));
    let mut o = good();
    o.hlc = hlc(3_600_000).0; // also far ahead: seen is checked first
    assert_eq!(rx.status(&o), (AckStatus::Duplicate, Reason::AlreadySeen));
}

#[test]
fn check_5_drift_bound_60_s() {
    let rx = Rx::new();
    let o = offer(dev(SENDER), 1, hlc(60_000), b"x");
    assert!(matches!(rx.check(&o), OfferCheck::NeedData(_)));
    let o = offer(dev(SENDER), 1, hlc(60_001), b"x");
    assert_eq!(
        rx.status(&o),
        (AckStatus::Invalid, Reason::ClockAhead { skew_ms: 60_001 })
    );
    // before direction
    let mut rx = Rx::new();
    rx.recv_allowed = false;
    assert_eq!(rx.status(&o).0, AckStatus::Invalid);
}

#[test]
fn check_6_receive_disabled() {
    let mut rx = Rx::new();
    rx.recv_allowed = false;
    let mut o = good();
    o.sensitivity = 1;
    assert_eq!(
        rx.status(&o),
        (AckStatus::RejectedPolicy, Reason::ReceiveDisabled)
    );
}

#[test]
fn check_7_sensitive() {
    let mut rx = Rx::new();
    for s in [1, 2, 77] {
        let mut o = good();
        o.sensitivity = s;
        o.reps[0].size = 1 << 30; // too large too: sensitivity first
        o.reps[0].inline_data = None;
        assert_eq!(
            rx.status(&o),
            (AckStatus::RejectedPolicy, Reason::SensitiveNotAccepted)
        );
    }
    rx.accept_sensitive = true;
    let mut o = good();
    o.sensitivity = 1;
    match rx.check(&o) {
        OfferCheck::NeedData(c) => assert!(c.sensitive),
        other => panic!("{other:?}"),
    }
}

#[test]
fn check_8_too_large() {
    let mut rx = Rx::new();
    rx.limits.max_clip_bytes = 1024;
    let data = vec![b'a'; 1025];
    let mut o = pull_offer(dev(SENDER), 1, hlc(0), &data);
    // also stale: size first
    rx.current = Some(current(hlc(10_000), dev(SENDER), b"z"));
    assert_eq!(
        rx.status(&o),
        (AckStatus::TooLarge, Reason::TooLarge { size: 1025 })
    );
    o.reps[0].size = 1024;
    assert_eq!(rx.status(&o), (AckStatus::Stale, Reason::Stale));
}

#[test]
fn check_9_stale_including_equal() {
    let mut rx = Rx::new();
    rx.current = Some(current(hlc(0), dev(SENDER), b"other"));
    assert_eq!(rx.status(&good()), (AckStatus::Stale, Reason::Stale)); // equal stamp
    rx.current = Some(current(hlc(0), dev(0x40), b"other"));
    assert!(matches!(rx.check(&good()), OfferCheck::NeedData(_))); // origin tie-break
    rx.current = Some(current(hlc(0), dev(0x60), b"other"));
    assert_eq!(rx.status(&good()).0, AckStatus::Stale);
    // stale before same-content
    rx.current = Some(current(hlc(1), dev(0x01), b"hello"));
    assert_eq!(rx.status(&good()).0, AckStatus::Stale);
}

#[test]
fn check_10_same_content() {
    let mut rx = Rx::new();
    rx.current = Some(current(hlc(-5), dev(0x01), b"hello"));
    match rx.check(&good()) {
        OfferCheck::SameContent(c) => assert_eq!(c.id, id(&good())),
        other => panic!("{other:?}"),
    }
}

fn candidate(data: &[u8]) -> Candidate {
    match Rx::new().check(&pull_offer(dev(SENDER), 2, hlc(0), data)) {
        OfferCheck::NeedData(c) => {
            assert!(c.inline.is_none());
            c
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn checks_12_to_14() {
    let c = candidate(b"pulled");
    // 12: hash
    let v = check_data(&c, b"pullex", None, &blake3_hash);
    assert_eq!(
        (v.status, v.reason),
        (AckStatus::Invalid, Reason::HashMismatch)
    );
    let v = check_data(&c, b"pulle", None, &blake3_hash);
    assert_eq!(v.status, AckStatus::Invalid);
    // 12: UTF-8 (hash matches the invalid bytes)
    let bad = [0xff, 0xfe];
    let c = candidate(&bad);
    let v = check_data(&c, &bad, None, &blake3_hash);
    assert_eq!(
        (v.status, v.reason),
        (AckStatus::Invalid, Reason::InvalidUtf8)
    );
    // 13: a newer item arrived meanwhile
    let c = candidate(b"pulled");
    let newer = current(hlc(1), dev(0x01), b"n");
    let v = check_data(&c, b"pulled", Some(&newer), &blake3_hash);
    assert_eq!(
        (v.status, v.reason),
        (AckStatus::Stale, Reason::StaleAfterData)
    );
    // 14
    let older = current(hlc(-1), dev(0x01), b"n");
    let v = check_data(&c, b"pulled", Some(&older), &blake3_hash);
    assert_eq!(v.status, AckStatus::Applied);
}

#[test]
fn seen_set_membership_per_status() {
    use AckStatus::*;
    for s in [Applied, Duplicate, Stale, RejectedPolicy, TooLarge] {
        assert!(adds_to_seen(s), "{s:?}");
    }
    for s in [RateLimited, Invalid, Unavailable, Unspecified] {
        assert!(!adds_to_seen(s), "{s:?}");
    }
}

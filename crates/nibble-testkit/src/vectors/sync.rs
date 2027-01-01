// SPDX-License-Identifier: GPL-3.0-or-later
//! Runners for the nibble-sync areas: hlc, lww, offer-decision.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use nibble_proto::v1::{AckStatus, ClipOffer, ErrorCode};
use nibble_proto::validate::EffectiveLimits;
use nibble_sync::receive::{CurrentItem, OfferCheck, ReceiverView, check_data, check_offer};
use nibble_sync::{ClipItemId, ContentHash, DeviceId, Hlc, HlcClock, SeenSet, Stamp};
use prost::Message;
use serde_json::{Value, json};

use super::{VectorFile, hex, u64_str};

pub fn hlc(f: &VectorFile) {
    for v in &f.vectors {
        let mut clock = HlcClock::new(Hlc(u64_str(&v.input["start"])));
        let mut got = Vec::new();
        for step in v.input["steps"].as_array().unwrap() {
            let wall = u64_str(&step["wall_ms"]);
            let value = match step["op"].as_str().unwrap() {
                "now" => clock.now(wall),
                "observe" => clock.observe(Hlc(u64_str(&step["m"])), wall),
                op => panic!("{}: unknown op {op}", v.id),
            };
            got.push(Value::String(value.0.to_string()));
        }
        assert_eq!(v.want()["values"], Value::Array(got), "{}", v.id);
    }
    assert!(f.vectors.len() >= 8);
}

fn device(v: &Value) -> DeviceId {
    DeviceId::from_slice(&hex(v)).unwrap()
}

fn stamp(s: &Value) -> Stamp {
    Stamp {
        hlc: Hlc(u64_str(&s["hlc"])),
        origin: device(&s["origin"]),
    }
}

pub fn lww(f: &VectorFile) {
    for v in &f.vectors {
        let got = match stamp(&v.input["a"]).cmp(&stamp(&v.input["b"])) {
            Ordering::Greater => "a",
            Ordering::Less => "b",
            Ordering::Equal => "equal",
        };
        assert_eq!(v.want()["newer"], got, "{}", v.id);
    }
}

/// `hash(mime, data)` of 05 §5.2 computed from the definition with BLAKE3 directly, without the
/// text validity checks of `nibble_crypto::content_hash`: the offer-decision vectors include
/// data that is not valid text (the engine must reject it at check 12 rather than trust a hash).
fn hasher(mime: &str, data: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"nibble clip v1");
    h.update(mime.as_bytes());
    h.update(&[0]);
    h.update(data);
    *h.finalize().as_bytes()
}

pub fn offer_decision(f: &VectorFile) {
    let mut checks = BTreeSet::new();
    for v in &f.vectors {
        let input = &v.input;
        let current = input.get("current").map(|c| {
            let origin = device(&c["origin"]);
            CurrentItem {
                // The id of the current item does not take part in the decision.
                id: ClipItemId { origin, counter: 1 },
                stamp: Stamp {
                    hlc: Hlc(u64_str(&c["hlc"])),
                    origin,
                },
                hash: ContentHash::from_slice(&hex(&c["hash"])).unwrap(),
            }
        });
        let mut seen = SeenSet::new();
        for s in input["seen"].as_array().unwrap() {
            seen.insert(ClipItemId {
                origin: device(&s["origin"]),
                counter: u64_str(&s["counter"]),
            });
        }
        let p = &input["policy"];
        let limits = EffectiveLimits {
            max_clip_bytes: u64_str(&p["max_clip_bytes"]),
            max_inline_bytes: u32::try_from(p["max_inline_bytes"].as_u64().unwrap()).unwrap(),
            ..EffectiveLimits::default()
        };
        let view = ReceiverView {
            local: device(&input["receiver"]),
            sender: device(&input["sender"]),
            wall_ms: u64_str(&input["now_ms"]),
            current: current.as_ref(),
            seen: &seen,
            rate_ok: p["rate_ok"].as_bool().unwrap(),
            recv_allowed: p["recv_allowed"].as_bool().unwrap(),
            accept_sensitive: p["accept_sensitive"].as_bool().unwrap(),
            limits,
            image_recv_allowed: p.get("image_recv_allowed") == Some(&json!(true)),
            max_image_bytes: p.get("max_image_bytes").map_or(0, u64_str),
        };
        let offer = ClipOffer::decode(hex(&input["offer_pb"]).as_slice()).unwrap();
        let got = match check_offer(&view, &offer, &hasher) {
            OfferCheck::BadRequest(_) => {
                json!({ "reply": ErrorCode::BadRequest.as_str_name(), "check": 2 })
            }
            OfferCheck::Final(r) => {
                json!({ "ack": r.status.as_str_name(), "check": r.reason.check() })
            }
            OfferCheck::SameContent(_) => {
                json!({ "ack": AckStatus::Duplicate.as_str_name(), "check": 10 })
            }
            OfferCheck::NeedData(c) => {
                let data = match (&c.inline, input.get("pull")) {
                    (Some(d), None) => Some(d.as_bytes().to_vec()),
                    (None, Some(p)) if p.get("failed").is_some() => None,
                    (None, Some(p)) => Some(hex(&p["data"])),
                    _ => panic!("{}: pull given iff there is no inline data", v.id),
                };
                match data {
                    None => json!({ "ack": AckStatus::Unavailable.as_str_name(), "check": 11 }),
                    Some(d) => {
                        let r = check_data(&c, &d, current.as_ref(), &hasher);
                        json!({ "ack": r.status.as_str_name(), "check": r.reason.check() })
                    }
                }
            }
        };
        assert_eq!(v.want(), got, "{}", v.id);
        checks.insert(got["check"].as_u64().unwrap());
    }
    // Every check except 13 (it needs a concurrent change during a pull; see
    // crates/nibble-sync/tests/engine.rs).
    let expected: BTreeSet<u64> = (1..=14).filter(|c| *c != 13).collect();
    assert_eq!(checks, expected);
}

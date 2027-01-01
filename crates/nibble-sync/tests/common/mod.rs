// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers of the nibble-sync tests.
#![allow(dead_code)]

use nibble_proto::v1::{ClipOffer, ClipRep};
use nibble_sync::policy::TEXT_MIME;
use nibble_sync::{ContentHash, DeviceId, Hlc, Time};

/// `hash(mime, data)` of 05 §5.2 with the real BLAKE3 (nibble-crypto implements the same,
/// and the core uses that one).
pub fn blake3_hash(mime: &str, data: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"nibble clip v1");
    h.update(mime.as_bytes());
    h.update(&[0]);
    h.update(data);
    *h.finalize().as_bytes()
}

pub fn hash(data: &[u8]) -> ContentHash {
    ContentHash(blake3_hash(TEXT_MIME, data))
}

pub fn dev(b: u8) -> DeviceId {
    DeviceId([b; 16])
}

pub const NOW: u64 = 1_765_000_000_000;

pub fn t(mono_ms: u64) -> Time {
    Time {
        wall_ms: NOW + mono_ms,
        mono_ms,
    }
}

/// A valid v1.0 offer from `origin` with inline `data`.
pub fn offer(origin: DeviceId, counter: u64, hlc: Hlc, data: &[u8]) -> ClipOffer {
    let h = hash(data).0.to_vec();
    ClipOffer {
        id: Some(nibble_proto::v1::ClipItemId {
            origin: origin.0.to_vec(),
            counter,
        }),
        hlc: hlc.0,
        content_hash: h.clone(),
        reps: vec![ClipRep {
            mime: TEXT_MIME.into(),
            size: data.len() as u64,
            hash: h,
            inline_data: Some(data.to_vec()),
        }],
        ..Default::default()
    }
}

/// The same offer without inline data (pull).
pub fn pull_offer(origin: DeviceId, counter: u64, hlc: Hlc, data: &[u8]) -> ClipOffer {
    let mut o = offer(origin, counter, hlc, data);
    o.reps[0].inline_data = None;
    o
}

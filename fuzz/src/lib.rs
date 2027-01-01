// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers of the fuzz targets. Each target in `fuzz_targets/` is one small file that
//! calls into here, so adding a target (transport streams, ...) is one file plus a `[[bin]]`
//! entry in `Cargo.toml`.
//!
//! Raw-byte targets share one input convention: the first byte(s) select parameters (caps,
//! chunking, message kind) and the rest is the payload, so seed corpora can be written by
//! hand (`fuzz/tools/make_seeds.py`).
#![forbid(unsafe_code)]

pub mod pairing;
pub mod readers;
pub mod scenario;

use nibble_proto::limits::{CONTROL_FRAME_CAP, PAIRING_FRAME_CAP, STREAM_HEADER_FRAME_CAP};

/// The three frame caps of 03 §3.6.
pub const CAPS: [u32; 3] = [
    CONTROL_FRAME_CAP,
    PAIRING_FRAME_CAP,
    STREAM_HEADER_FRAME_CAP,
];

/// Split `data` into chunks whose sizes come from `seed` (a tiny xorshift), so the same input
/// always gives the same chunking. Sizes are 1..=64 for most chunks and occasionally larger, to
/// hit the "whole body present" and the "body arrives in pieces" paths of the decoder.
pub fn chunks(seed: u8, data: &[u8]) -> Vec<&[u8]> {
    let mut state = u32::from(seed) | 0x100;
    let mut out = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let size = match state % 16 {
            0 => 1 + (state >> 8) as usize % 4096,
            1..=3 => 1,
            _ => 1 + (state >> 8) as usize % 64,
        };
        let (head, tail) = rest.split_at(size.min(rest.len()));
        out.push(head);
        rest = tail;
    }
    out
}

/// The content hasher used by the sync targets: the real `nibble-crypto` hash, and for inputs
/// it refuses (non-UTF-8 text, empty text) a plain BLAKE3 of the data, so that every input has
/// a deterministic hash and "valid hash, invalid UTF-8" is reachable.
pub fn content_hash(mime: &str, data: &[u8]) -> [u8; 32] {
    match nibble_crypto::content_hash(mime, data) {
        Ok(h) => *h.as_bytes(),
        Err(_) => *blake3::hash(data).as_bytes(),
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure sync engine: HLC, item IDs, seen-set, last-writer-wins, policy, offline queue. No I/O.
//!
//! Normative text: docs/protocol/05 (clipboard sync), 04 §4.4 (clip messages), 07 §7.1 (limits).
//! Nothing here does I/O, reads a clock or draws randomness: wall-clock and monotonic time are
//! inputs ([`Time`]), and the content hash is a caller-supplied [`ContentHasher`] (BLAKE3 from
//! `nibble-crypto`, 05 §5.2). The same inputs always give the same outputs.
//!
//! Layers, bottom up:
//! - [`id`]: [`DeviceId`] and [`ClipItemId`] (05 §5.1).
//! - [`hlc`]: the hybrid logical clock with its drift bound (05 §5.3).
//! - [`lww`]: the `(hlc, origin)` order (05 §5.4).
//! - [`seen`]: the 256-entry seen-set (05 §5.5).
//! - [`policy`]: limits, `clip.text` parameters, TTL rules, never-synced content (05 §5.7–5.10).
//! - [`rate`]: the per-peer offer token bucket (05 §5.5 check 1).
//! - [`receive`]: the offer decision of 05 §5.5 as pure functions.
//! - [`engine`]: the sans-I/O state machine that drives everything ([`Engine`]).
//!
//! Direct-only sync (05 §5.7) is enforced on both sides: the engine can only build
//! offers from its own [`engine::OwnItem`]s, whose origin is always the local device, and
//! [`receive::check_offer`] rejects offers whose origin is not the authenticated sender.
//!
//! Neither outputs nor events expose clipboard data or content hashes in their `Debug` output
//! (07 §7.6): [`ClipData`] and [`ContentHash`] print only their length / a placeholder.
#![forbid(unsafe_code)]

pub mod engine;
pub mod hlc;
pub mod id;
pub mod image;
pub mod lww;
pub mod policy;
pub mod rate;
pub mod receive;
pub mod seen;

use std::fmt;
use std::sync::Arc;

pub use engine::{Config, Engine, Event, HeldItem, Output, PersistentState, ReceivedItem, Time};
pub use hlc::{Hlc, HlcClock};
pub use id::{ClipItemId, DeviceId};
pub use image::{DEFAULT_MAX_IMAGE_BYTES, ImageFormat, MAX_IMAGE_BYTES_CEILING};
pub use lww::Stamp;
pub use policy::{
    ClipImageParams, ClipTextParams, Direction, ImageCaps, PeerPolicy, RecvMode, SendMode,
    SessionCaps,
};
pub use seen::SeenSet;

/// A 32-byte content hash (05 §5.2). `Debug` does not show it (07 §7.6).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentHash(pub [u8; 32]);

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContentHash(<redacted>)")
    }
}

impl ContentHash {
    /// From a wire field; `None` unless exactly 32 bytes.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

/// Clipboard bytes, shared cheaply between outputs. `Debug` shows only the length (07 §7.6).
#[derive(Clone, PartialEq, Eq)]
pub struct ClipData(Arc<[u8]>);

impl fmt::Debug for ClipData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClipData(<{} bytes>)", self.0.len())
    }
}

impl ClipData {
    /// Wrap bytes.
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self(bytes.into())
    }

    /// The bytes, shared (no copy).
    pub fn shared(&self) -> Arc<[u8]> {
        Arc::clone(&self.0)
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True if there are no bytes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl AsRef<[u8]> for ClipData {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// `hash(mime, data)` of 05 §5.2. Implemented by `nibble-crypto` (BLAKE3); tests may use any
/// collision-free stand-in. Closures `Fn(&str, &[u8]) -> [u8; 32]` implement it.
pub trait ContentHasher {
    /// The content hash of `data` under the canonical `mime`.
    fn content_hash(&self, mime: &str, data: &[u8]) -> ContentHash;
}

impl<F: Fn(&str, &[u8]) -> [u8; 32]> ContentHasher for F {
    fn content_hash(&self, mime: &str, data: &[u8]) -> ContentHash {
        ContentHash(self(mime, data))
    }
}

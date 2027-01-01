// SPDX-License-Identifier: GPL-3.0-or-later
//! Device IDs and clipboard item identity (docs/protocol/05 §5.1, 01 §1.3).

use std::fmt;

use nibble_proto::limits::DEVICE_ID_BYTES;
use nibble_proto::v1;
use nibble_proto::validate::{self, ItemIdError};

/// A device ID: the first 16 bytes of `SHA-256(pk)` (01 §1.3).
///
/// Minimal stand-in so this crate does not depend on `nibble-crypto`, which derives device IDs
/// from keys; the core converts between the two types. Ordered byte-wise, as 05 §5.4 requires.
/// Device IDs are not secret and may be logged (07 §7.6); `Debug` shows lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub [u8; DEVICE_ID_BYTES]);

impl DeviceId {
    /// From a wire field; `None` unless exactly 16 bytes.
    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    /// The raw bytes.
    pub fn as_bytes(&self) -> &[u8; DEVICE_ID_BYTES] {
        &self.0
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({self})")
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// `ClipItemId{origin, counter}`: globally unique item identity (05 §5.1).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClipItemId {
    /// The device where the copy happened.
    pub origin: DeviceId,
    /// Per-origin counter, ≥ 1, strictly increasing.
    pub counter: u64,
}

impl fmt::Debug for ClipItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClipItemId({}.{})", self.origin, self.counter)
    }
}

impl ClipItemId {
    /// Validate and convert the wire form (04 §4.4).
    pub fn from_wire(id: Option<&v1::ClipItemId>) -> Result<Self, ItemIdError> {
        let id = validate::clip_item_id(id)?;
        let origin =
            DeviceId::from_slice(&id.origin).ok_or(ItemIdError::OriginLength(id.origin.len()))?;
        Ok(Self {
            origin,
            counter: id.counter,
        })
    }

    /// The wire form.
    pub fn to_wire(&self) -> v1::ClipItemId {
        v1::ClipItemId {
            origin: self.origin.0.to_vec(),
            counter: self.counter,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip_and_errors() {
        let id = ClipItemId {
            origin: DeviceId([7; 16]),
            counter: 9,
        };
        assert_eq!(ClipItemId::from_wire(Some(&id.to_wire())), Ok(id));
        assert_eq!(ClipItemId::from_wire(None), Err(ItemIdError::Missing));
        let mut w = id.to_wire();
        w.counter = 0;
        assert_eq!(
            ClipItemId::from_wire(Some(&w)),
            Err(ItemIdError::ZeroCounter)
        );
        w.counter = 1;
        w.origin.push(0);
        assert_eq!(
            ClipItemId::from_wire(Some(&w)),
            Err(ItemIdError::OriginLength(17))
        );
        assert_eq!(
            format!("{id:?}"),
            format!("ClipItemId({}.9)", "07".repeat(16))
        );
    }

    #[test]
    fn device_ids_order_bytewise() {
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        a[0] = 1;
        b[15] = 0xff;
        assert!(DeviceId(a) > DeviceId(b));
    }
}

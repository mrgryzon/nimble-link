// SPDX-License-Identifier: GPL-3.0-or-later
//! Last-writer-wins order (docs/protocol/05 §5.4).

use std::cmp::Ordering;

use crate::hlc::Hlc;
use crate::id::DeviceId;

/// `(hlc, origin)` of an item: compared by `hlc` as an unsigned integer, then `origin`
/// byte-wise. The greater one is newer. (Field order matters for the derived `Ord`.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp {
    /// The item's HLC.
    pub hlc: Hlc,
    /// The item's origin device.
    pub origin: DeviceId,
}

/// Compare two stamps: `Greater` means `a` is newer.
pub fn compare(a: &Stamp, b: &Stamp) -> Ordering {
    a.cmp(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(hlc: u64, o: u8) -> Stamp {
        Stamp {
            hlc: Hlc(hlc),
            origin: DeviceId([o; 16]),
        }
    }

    #[test]
    fn hlc_first_then_origin() {
        assert_eq!(compare(&s(2, 0), &s(1, 9)), Ordering::Greater);
        assert_eq!(compare(&s(1, 9), &s(1, 8)), Ordering::Greater);
        assert_eq!(compare(&s(1, 8), &s(1, 8)), Ordering::Equal);
        assert_eq!(compare(&s(1, 0), &s(u64::MAX, 0)), Ordering::Less);
    }
}

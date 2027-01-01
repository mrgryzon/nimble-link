// SPDX-License-Identifier: GPL-3.0-or-later
//! The seen-set: an LRU of the last [`SEEN_SET_CAPACITY`] `ClipItemId`s (docs/protocol/05 §5.5).

use std::collections::VecDeque;

use crate::id::ClipItemId;

/// Size of the seen-set (05 §5.5, 07 §7.1).
pub const SEEN_SET_CAPACITY: usize = 256;

/// LRU set of item IDs whose offers got a final ack that adds them (05 §5.5). Inserting an ID
/// that is already present makes it the most recent one. Lookups do not change the order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenSet {
    // Oldest first. 256 entries: a linear scan is cheaper than hashing and keeps it simple.
    ids: VecDeque<ClipItemId>,
}

impl SeenSet {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// True if `id` is in the set.
    pub fn contains(&self, id: &ClipItemId) -> bool {
        self.ids.contains(id)
    }

    /// Add `id` as the most recent entry, evicting the oldest one beyond the capacity.
    pub fn insert(&mut self, id: ClipItemId) {
        if let Some(pos) = self.ids.iter().position(|x| *x == id) {
            self.ids.remove(pos);
        }
        if self.ids.len() == SEEN_SET_CAPACITY {
            self.ids.pop_front();
        }
        self.ids.push_back(id);
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// True if empty.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::DeviceId;

    fn id(n: u64) -> ClipItemId {
        ClipItemId {
            origin: DeviceId([1; 16]),
            counter: n,
        }
    }

    #[test]
    fn evicts_least_recently_inserted() {
        let mut s = SeenSet::new();
        for n in 1..=256 {
            s.insert(id(n));
        }
        assert_eq!(s.len(), 256);
        s.insert(id(1)); // refresh 1: now 2 is the oldest
        s.insert(id(300));
        assert_eq!(s.len(), 256);
        assert!(s.contains(&id(1)));
        assert!(!s.contains(&id(2)));
        assert!(s.contains(&id(3)));
        assert!(s.contains(&id(300)));
    }
}

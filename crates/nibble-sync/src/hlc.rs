// SPDX-License-Identifier: GPL-3.0-or-later
//! Hybrid logical clock (docs/protocol/05 §5.3).
//!
//! `L` is 64 bits: the upper 48 are Unix milliseconds (`L.ms`), the lower 16 a logical counter
//! (`L.c`). Wall-clock time is an input; nothing here reads a clock.

use std::fmt;

/// Largest representable `ms` (48 bits). Wall-clock values above it are clamped to it.
pub const MAX_MS: u64 = (1 << 48) - 1;
/// Largest logical counter value.
pub const MAX_LOGICAL: u16 = u16::MAX;

/// Drift bound: an offer whose `hlc.ms` is more than this many milliseconds ahead of the
/// receiver's wall clock is rejected with `INVALID` (05 §5.3, 07 §7.1; 60 s per ADR 0010 #6).
pub const MAX_DRIFT_MS: u64 = 60_000;

/// One HLC value. Ordered as an unsigned integer (05 §5.4).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Hlc(pub u64);

impl Hlc {
    /// `(ms, c)`; `ms` is clamped to [`MAX_MS`].
    pub fn new(ms: u64, c: u16) -> Self {
        Self((ms.min(MAX_MS) << 16) | u64::from(c))
    }

    /// `L.ms`: Unix time in milliseconds.
    pub fn ms(self) -> u64 {
        self.0 >> 16
    }

    /// `L.c`: the logical counter.
    pub fn logical(self) -> u16 {
        (self.0 & 0xffff) as u16
    }

    /// `(ms, c + 1)`, or `(ms + 1, 0)` if `c` is at its maximum ("overflow rule"). At the very
    /// end of the 48-bit range the value saturates instead of wrapping.
    fn bump(ms: u64, c: u16) -> Self {
        match c.checked_add(1) {
            Some(c) => Self::new(ms, c),
            None if ms < MAX_MS => Self::new(ms + 1, 0),
            None => Self::new(MAX_MS, MAX_LOGICAL),
        }
    }

    /// How far `self.ms` is ahead of `wall_ms`, if more than [`MAX_DRIFT_MS`] (check 5 of
    /// 05 §5.5). Returns the skew in milliseconds.
    pub fn ahead_of(self, wall_ms: u64) -> Option<u64> {
        let skew = self.ms().saturating_sub(wall_ms.min(MAX_MS));
        (skew > MAX_DRIFT_MS).then_some(skew)
    }
}

impl fmt::Debug for Hlc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hlc({}.{})", self.ms(), self.logical())
    }
}

/// A device's clock state `L`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlcClock {
    last: Hlc,
}

impl HlcClock {
    /// Start from a persisted value (or `Hlc(0)` on first start).
    pub fn new(start: Hlc) -> Self {
        Self { last: start }
    }

    /// The current `L`, e.g. to persist it.
    pub fn value(&self) -> Hlc {
        self.last
    }

    /// `now()`: the HLC of a new local item.
    pub fn now(&mut self, wall_ms: u64) -> Hlc {
        let pt = wall_ms.min(MAX_MS);
        let l = self.last;
        self.last = if pt > l.ms() {
            Hlc::new(pt, 0)
        } else {
            Hlc::bump(l.ms(), l.logical())
        };
        self.last
    }

    /// `observe(m)`: an offer with HLC `m` was applied (or acked `DUPLICATE` at check 10).
    pub fn observe(&mut self, m: Hlc, wall_ms: u64) -> Hlc {
        let pt = wall_ms.min(MAX_MS);
        let l = self.last;
        let ms = l.ms().max(m.ms()).max(pt);
        self.last = if ms == l.ms() && ms == m.ms() {
            Hlc::bump(ms, l.logical().max(m.logical()))
        } else if ms == l.ms() {
            Hlc::bump(ms, l.logical())
        } else if ms == m.ms() {
            Hlc::bump(ms, m.logical())
        } else {
            Hlc::new(ms, 0)
        };
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_uses_wall_clock_or_counts() {
        let mut c = HlcClock::new(Hlc(0));
        assert_eq!(c.now(1000), Hlc::new(1000, 0));
        assert_eq!(c.now(1000), Hlc::new(1000, 1));
        assert_eq!(c.now(999), Hlc::new(1000, 2)); // wall clock went back
        assert_eq!(c.now(1001), Hlc::new(1001, 0));
    }

    #[test]
    fn now_overflow_moves_to_next_ms() {
        let mut c = HlcClock::new(Hlc::new(5, MAX_LOGICAL));
        assert_eq!(c.now(5), Hlc::new(6, 0));
        let mut c = HlcClock::new(Hlc::new(MAX_MS, MAX_LOGICAL));
        assert_eq!(c.now(u64::MAX), Hlc::new(MAX_MS, MAX_LOGICAL));
    }

    #[test]
    fn observe_cases() {
        // ms == L.ms == m.ms
        let mut c = HlcClock::new(Hlc::new(10, 3));
        assert_eq!(c.observe(Hlc::new(10, 7), 5), Hlc::new(10, 8));
        // ms == L.ms only
        let mut c = HlcClock::new(Hlc::new(10, 3));
        assert_eq!(c.observe(Hlc::new(9, 7), 5), Hlc::new(10, 4));
        // ms == m.ms only
        let mut c = HlcClock::new(Hlc::new(10, 3));
        assert_eq!(c.observe(Hlc::new(12, 7), 5), Hlc::new(12, 8));
        // wall clock wins
        let mut c = HlcClock::new(Hlc::new(10, 3));
        assert_eq!(c.observe(Hlc::new(12, 7), 20), Hlc::new(20, 0));
        // overflow
        let mut c = HlcClock::new(Hlc::new(10, MAX_LOGICAL));
        assert_eq!(c.observe(Hlc::new(10, 1), 0), Hlc::new(11, 0));
        // wall clock equal to both: still counts
        let mut c = HlcClock::new(Hlc::new(10, 3));
        assert_eq!(c.observe(Hlc::new(10, 1), 10), Hlc::new(10, 4));
    }

    #[test]
    fn drift_bound_is_60_s() {
        let wall = 1_000_000;
        assert_eq!(Hlc::new(wall + MAX_DRIFT_MS, 9).ahead_of(wall), None);
        assert_eq!(
            Hlc::new(wall + MAX_DRIFT_MS + 1, 0).ahead_of(wall),
            Some(60_001)
        );
        assert_eq!(Hlc::new(0, 0).ahead_of(wall), None);
        assert_eq!(MAX_DRIFT_MS, 60_000);
    }

    #[test]
    fn parts() {
        let h = Hlc::new(0x1234_5678_9abc, 0xdef0);
        assert_eq!(h.0, 0x1234_5678_9abc_def0);
        assert_eq!((h.ms(), h.logical()), (0x1234_5678_9abc, 0xdef0));
        assert_eq!(Hlc::new(u64::MAX, 0).ms(), MAX_MS);
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic rate limiters on a caller-supplied monotonic clock (milliseconds).
//!
//! Used for: `Error`s sent (≤ 10/s per connection, 04 §4.1), received `Error`s logged
//! (≤ 1/s per peer, 07 §7.6), `Ping` and `CapabilityUpdate` processed (≤ 1/s, 04 §4.3), the
//! pre-auth per-source bucket (burst 8, 1/s, 07 §7.1), and the `RATE_LIMITED` close rule
//! (sustained > 5× the limit for 10 s, 07 §7.2).

use std::collections::VecDeque;

/// Tokens are kept in thousandths, so a rate in tokens per second refills per millisecond.
const MILLI: u64 = 1000;

/// A token bucket: `burst` tokens, refilled at `per_sec` tokens per second. Starts full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBucket {
    burst: u64,
    per_sec: u64,
    milli_tokens: u64,
    last_ms: u64,
}

impl TokenBucket {
    /// A full bucket at `now_ms`. `burst` and `per_sec` are at least 1.
    pub fn new(burst: u32, per_sec: u32, now_ms: u64) -> Self {
        let burst = u64::from(burst.max(1));
        Self {
            burst,
            per_sec: u64::from(per_sec.max(1)),
            milli_tokens: burst * MILLI,
            last_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        self.last_ms = self.last_ms.max(now_ms);
        self.milli_tokens = self
            .milli_tokens
            .saturating_add(elapsed.saturating_mul(self.per_sec))
            .min(self.burst * MILLI);
    }

    /// Take one token if there is one.
    pub fn try_take(&mut self, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.milli_tokens >= MILLI {
            self.milli_tokens -= MILLI;
            true
        } else {
            false
        }
    }

    /// True if the bucket is full at `now_ms` (it can be forgotten without changing behaviour).
    pub fn is_full(&mut self, now_ms: u64) -> bool {
        self.refill(now_ms);
        self.milli_tokens == self.burst * MILLI
    }
}

/// "At most one per `interval_ms`": the first event passes, later ones pass once
/// `interval_ms` has elapsed since the last one that passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interval {
    interval_ms: u64,
    last_ms: Option<u64>,
}

impl Interval {
    /// A limiter that lets one event through per `interval_ms`.
    pub fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            last_ms: None,
        }
    }

    /// Does this event pass?
    pub fn allow(&mut self, now_ms: u64) -> bool {
        match self.last_ms {
            Some(last) if now_ms.saturating_sub(last) < self.interval_ms => false,
            _ => {
                self.last_ms = Some(now_ms);
                true
            }
        }
    }
}

/// Detects a peer that sends far above a processing limit: more than `max_events` events in
/// any window of `window_ms` (07 §7.2 `RATE_LIMITED`: > 5× the limit for 10 s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloodDetector {
    window_ms: u64,
    max_events: usize,
    times: VecDeque<u64>,
}

impl FloodDetector {
    /// More than `max_events` within `window_ms` is a flood.
    pub fn new(window_ms: u64, max_events: usize) -> Self {
        Self {
            window_ms,
            max_events,
            times: VecDeque::new(),
        }
    }

    /// The `RATE_LIMITED` rule for a limit of `per_sec` events per second: more than
    /// `5 × per_sec × 10` events within 10 s.
    pub fn for_rate(per_sec: u32) -> Self {
        Self::new(10_000, 50 * per_sec.max(1) as usize)
    }

    /// Record one event; true if the peer is now flooding.
    pub fn record(&mut self, now_ms: u64) -> bool {
        while self
            .times
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) >= self.window_ms)
        {
            self.times.pop_front();
        }
        self.times.push_back(now_ms);
        self.times.len() > self.max_events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_burst_and_refill() {
        let mut b = TokenBucket::new(10, 10, 0);
        assert!((0..10).all(|_| b.try_take(0)));
        assert!(!b.try_take(0));
        assert!(!b.try_take(99));
        assert!(b.try_take(100));
        assert!(!b.try_take(100));
        assert!(b.is_full(10_000));
    }

    #[test]
    fn interval_one_per_second() {
        let mut i = Interval::new(1000);
        assert!(i.allow(5));
        assert!(!i.allow(500));
        assert!(!i.allow(1004));
        assert!(i.allow(1005));
    }

    #[test]
    fn flood_after_five_times_the_limit_for_ten_seconds() {
        let mut f = FloodDetector::for_rate(1);
        // 5/s for 10 s is the threshold, not yet a flood.
        let mut flooded = false;
        for i in 0..50u64 {
            flooded |= f.record(i * 200);
        }
        assert!(!flooded);
        assert!(f.record(9_999));
        // After a quiet window it recovers.
        let mut f = FloodDetector::for_rate(1);
        for i in 0..40u64 {
            assert!(!f.record(i * 100));
        }
        assert!(!f.record(20_000));
    }
}

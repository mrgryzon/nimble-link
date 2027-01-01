// SPDX-License-Identifier: GPL-3.0-or-later
//! Token bucket for `ClipOffer`s per peer (docs/protocol/05 §5.5 check 1, 07 §7.1).
//!
//! Integer arithmetic on a caller-supplied monotonic clock, so it is deterministic.

/// Tokens are kept in thousandths so a rate in tokens per second refills per millisecond.
const MILLI: u64 = 1000;

/// A token bucket: `burst` tokens, refilled at `rate` tokens per second. It starts full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBucket {
    burst: u64,
    rate: u64,
    milli_tokens: u64,
    last_ms: u64,
}

impl TokenBucket {
    /// A full bucket at monotonic time `now_ms`. `burst` and `rate` are at least 1.
    pub fn new(burst: u32, rate: u32, now_ms: u64) -> Self {
        let burst = u64::from(burst.max(1));
        Self {
            burst,
            rate: u64::from(rate.max(1)),
            milli_tokens: burst * MILLI,
            last_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        self.last_ms = self.last_ms.max(now_ms);
        self.milli_tokens = self
            .milli_tokens
            .saturating_add(elapsed.saturating_mul(self.rate))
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

    /// True if a token is available (without taking it).
    pub fn ready(&mut self, now_ms: u64) -> bool {
        self.refill(now_ms);
        self.milli_tokens >= MILLI
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_rate() {
        let mut b = TokenBucket::new(10, 2, 0);
        for _ in 0..10 {
            assert!(b.try_take(0));
        }
        assert!(!b.try_take(0));
        assert!(!b.try_take(499));
        assert!(b.try_take(500)); // 2/s: one token per 500 ms
        assert!(!b.try_take(500));
        assert!(b.ready(1000));
        // never above burst
        let mut b = TokenBucket::new(1, 2, 0);
        assert!(b.try_take(1_000_000));
        assert!(!b.try_take(1_000_000));
        // time going backwards does not refill or panic
        assert!(!b.try_take(5));
    }
}

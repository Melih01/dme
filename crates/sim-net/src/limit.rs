//! Rate limiting: a token bucket. The server uses it to limit packets from every known
//! client and from not-yet-known addresses, so a flood cannot slow down a match's simulation.
//!
//! Time comes from the caller (milliseconds); like the drivers, it never reads the clock itself.

#[derive(Copy, Clone, Debug)]
pub struct RateLimit {
    /// Tokens added per second.
    pub per_second: f64,
    /// Bucket capacity (allowance for short bursts).
    pub burst: f64,
}

#[derive(Copy, Clone, Debug)]
pub struct Bucket {
    tokens: f64,
    last_ms: u64,
}

impl Bucket {
    pub fn new(limit: RateLimit, now_ms: u64) -> Self {
        Bucket { tokens: limit.burst, last_ms: now_ms }
    }

    /// Tries to spend one token; returns `false` if the bucket is empty (the packet is dropped).
    pub fn take(&mut self, limit: RateLimit, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        self.last_ms = self.last_ms.max(now_ms);
        self.tokens = (self.tokens + elapsed * limit.per_second).min(limit.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// A small, bounded table of buckets for unknown addresses. When the table is full, the
/// least recently seen address is evicted, so memory does not grow with the attacker's address count.
pub struct AddrLimiter<A> {
    limit: RateLimit,
    entries: Vec<(A, Bucket)>,
    capacity: usize,
}

impl<A: Copy + Eq> AddrLimiter<A> {
    pub fn new(limit: RateLimit, capacity: usize) -> Self {
        AddrLimiter { limit, entries: Vec::new(), capacity: capacity.max(1) }
    }

    pub fn take(&mut self, addr: A, now_ms: u64) -> bool {
        if let Some(i) = self.entries.iter().position(|(a, _)| *a == addr) {
            return self.entries[i].1.take(self.limit, now_ms);
        }
        if self.entries.len() >= self.capacity {
            let oldest = (0..self.entries.len()).min_by_key(|&i| self.entries[i].1.last_ms).unwrap();
            self.entries.swap_remove(oldest);
        }
        let mut bucket = Bucket::new(self.limit, now_ms);
        let ok = bucket.take(self.limit, now_ms);
        self.entries.push((addr, bucket));
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const L: RateLimit = RateLimit { per_second: 10.0, burst: 5.0 };

    #[test]
    fn bucket_allows_burst_then_refills_at_rate() {
        let mut b = Bucket::new(L, 0);
        assert_eq!((0..8).filter(|_| b.take(L, 0)).count(), 5);
        // 10/s: 3 tokens in 300 ms.
        assert_eq!((0..8).filter(|_| b.take(L, 300)).count(), 3);
        // A long wait does not exceed capacity.
        assert_eq!((0..20).filter(|_| b.take(L, 60_000)).count(), 5);
    }

    #[test]
    fn addr_limiter_is_per_address_and_bounded() {
        let mut l = AddrLimiter::new(L, 4);
        assert_eq!((0..10).filter(|_| l.take(1u32, 0)).count(), 5);
        assert!(l.take(2u32, 0), "other addresses are unaffected");
        for a in 10..1000u32 {
            l.take(a, 1);
        }
        assert!(l.entries.len() <= 4);
    }
}

//! Lock-free async virtual-clock byte-rate limiter shared across concurrent transfer streams.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::types::RateLimit;

/// Maximum credit burst allowed after idle time (keeps pacing smooth across streams).
const MAX_BURST_NS: u64 = 20_000_000; // 20 ms

/// Shared lock-free pacer enforcing an aggregate [`RateLimit`] across concurrent streams.
#[derive(Debug)]
pub(crate) struct ByteLimiter {
    bytes_per_sec: NonZeroU64,
    start: Instant,
    next_free_ns: AtomicU64,
}

impl ByteLimiter {
    pub fn new(limit: RateLimit) -> Self {
        Self {
            bytes_per_sec: limit.bytes_per_sec(),
            start: Instant::now(),
            next_free_ns: AtomicU64::new(0),
        }
    }

    /// Suggested slice size (~25 ms of wire time, clamped to `[4 KB, max_slice]`) so pacing stays smooth.
    pub fn slice_size(&self, max_slice: usize) -> usize {
        let target = (self.bytes_per_sec.get() / 40) as usize;
        target.clamp(4 * 1024, max_slice.max(4 * 1024))
    }

    /// Reserves bandwidth for `bytes`, sleeping as needed until the slot arrives.
    ///
    /// Returns `false` if `cancel` fired before the wait finished.
    pub async fn acquire(&self, bytes: usize, cancel: &CancellationToken) -> bool {
        if bytes == 0 {
            return !cancel.is_cancelled();
        }
        let cost_ns = ((bytes as u128).saturating_mul(1_000_000_000)
            / (self.bytes_per_sec.get() as u128))
            .min(u64::MAX as u128) as u64;

        let now_ns = self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let floor = now_ns.saturating_sub(MAX_BURST_NS);

        // Lock-free CAS reservation of the next virtual transmission slot.
        let prev = self
            .next_free_ns
            .update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                cur.max(floor).saturating_add(cost_ns)
            });
        let scheduled = prev.max(floor);

        let wait_ns = scheduled.saturating_sub(now_ns);
        if wait_ns == 0 {
            return !cancel.is_cancelled();
        }

        tokio::select! {
            _ = cancel.cancelled() => false,
            _ = tokio::time::sleep(Duration::from_nanos(wait_ns)) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn byte_limiter_paces_and_honors_cancellation() {
        // 800 kbps = 100_000 bytes/sec => 40_000 bytes should take ~380-400 ms (minus 20ms burst).
        let limiter = ByteLimiter::new(RateLimit::from_bps(800_000).unwrap());
        let cancel = CancellationToken::new();
        let start = Instant::now();
        for _ in 0..4 {
            assert!(limiter.acquire(10_000, &cancel).await);
        }
        assert!(start.elapsed() >= Duration::from_millis(250));

        cancel.cancel();
        let cancel_start = Instant::now();
        assert!(!limiter.acquire(1_000_000, &cancel).await);
        assert!(cancel_start.elapsed() < Duration::from_millis(50));
    }
}

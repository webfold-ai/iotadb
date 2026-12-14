//! Injected monotonic clock for the `GroupCommit` time bound.
//!
//! [`crate::Log`] never reads wall-clock time itself. When the active
//! [`crate::FsyncPolicy`] carries a `max_delay`, the log asks its [`Clock`] for
//! the current tick, and compares ticks only (integers, saturating subtraction).
//! That keeps the delay logic a pure integer function of the clock the *owner*
//! supplies, so a test drives it with [`ManualClock`] and never sleeps.
//!
//! ## Tick unit
//!
//! **One tick is one millisecond.** `max_delay` in a policy is in the same
//! unit. [`TICKS_PER_SECOND`] is the single place that fixes this; callers
//! derive a `max_delay` from it (`50 * TICKS_PER_SECOND / 1000`) rather than
//! hard-coding a number, so a unit mismatch cannot silently scale the guarantee
//! by 1000x. A custom `Clock` impl must use the same unit.
//!
//! ## Contract
//!
//! `now()` is monotonic non-decreasing for one clock instance. The log is
//! defensive anyway: ages are computed with `saturating_sub`, so a clock that
//! steps backwards makes a record look *younger*, never panics.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Ticks per second. One tick is one millisecond.
pub const TICKS_PER_SECOND: u64 = 1000;

/// A caller-supplied source of monotonic ticks (1 tick = 1 ms).
pub trait Clock {
    /// Current tick. Monotonic non-decreasing; the epoch is arbitrary (only
    /// differences are used).
    fn now(&self) -> u64;
}

/// Real monotonic clock: milliseconds since construction, from
/// [`std::time::Instant`] (never goes backwards, unaffected by wall-clock
/// adjustments).
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        // u128 -> u64: saturates after ~584 million years.
        let ms = self.origin.elapsed().as_millis();
        if ms > u64::MAX as u128 {
            u64::MAX
        } else {
            ms as u64
        }
    }
}

/// Test clock: ticks only move when the test says so. Clones share the same
/// counter, so a test keeps one handle, gives a clone to the [`crate::Log`],
/// and advances time from outside.
#[derive(Clone, Debug, Default)]
pub struct ManualClock {
    ticks: Arc<AtomicU64>,
}

impl ManualClock {
    pub fn new(start: u64) -> Self {
        Self {
            ticks: Arc::new(AtomicU64::new(start)),
        }
    }

    /// Move time forward by `delta` ticks.
    pub fn advance(&self, delta: u64) {
        self.ticks.fetch_add(delta, Ordering::SeqCst);
    }

    /// Set the absolute tick (tests only; may move backwards on purpose to
    /// exercise the saturating-age path).
    pub fn set(&self, tick: u64) {
        self.ticks.store(tick, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> u64 {
        self.ticks.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_clones_share_time() {
        let a = ManualClock::new(10);
        let b = a.clone();
        a.advance(5);
        assert_eq!(b.now(), 15);
        b.set(3);
        assert_eq!(a.now(), 3);
    }

    #[test]
    fn system_clock_is_monotonic() {
        let c = SystemClock::new();
        let t0 = c.now();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let t1 = c.now();
        assert!(
            t1 >= t0 + 2,
            "3 ms sleep must advance >= 2 ticks: {t0} -> {t1}"
        );
    }
}

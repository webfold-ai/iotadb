//! Fsync policy — when does an `append` call guarantee that bytes are durably
//! committed to stable storage?
//!
//! Three modes, each with a documented durability guarantee in rustdoc. The
//! `Log` impl consults the policy after each `append` (and on flush/explicit
//! sync). The policy itself is a small enum, no closures — Aeneas-extractable.
//!
//! ## The `GroupCommit` time bound (G14)
//!
//! A count/byte-only group commit has a hole: on a quiet log the last
//! acknowledged records stay unsynced *forever*, because nothing ever closes
//! the group. `GroupCommit` therefore carries an optional `max_delay` (in
//! [`crate::clock`] ticks, 1 tick = 1 ms), measured against a caller-injected
//! [`crate::Clock`]. The exact guarantee is stated on [`FsyncPolicy`].

/// When an append returns to the caller, how durable is the record on disk?
///
/// **Durability guarantee** is stated in terms of what survives a process crash
/// (the OS may still buffer writes in page cache) AND a power loss / kernel
/// panic (the disk itself must have the bytes — the only way to know this is
/// `fsync`/`fdatasync`). "Durable" below means *fsynced*.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsyncPolicy {
    /// **EveryRecord** — `fsync`/`fdatasync` after every append. The strongest
    /// guarantee: every record returned by `append` is durable through a power
    /// loss. Cost: one fsync per record.
    EveryRecord,

    /// **GroupCommit** — `fsync` after `max_records` appends OR after
    /// `max_bytes` appended (whichever first), OR once the oldest un-synced
    /// record is at least `max_delay` ticks old.
    ///
    /// ### Guarantee with `max_delay: Some(d)`
    ///
    /// *A record acknowledged at tick `t` is durable by tick `t + d` provided
    /// that, at some tick in `[t + d, ...)`, the owner calls
    /// [`crate::Log::flush_due`] or any further `append` happens.* The check is
    /// `age >= d` where `age = now - (tick of the oldest un-synced append)`,
    /// so `d = 0` degenerates to "sync at the next call".
    ///
    /// Records are made durable in append order (a sync covers everything
    /// before it), so "the oldest un-synced record is no older than `d`" bounds
    /// *every* un-synced record's age.
    ///
    /// ### Residual window (what this does NOT promise)
    ///
    /// - **Idle log, nobody calls in:** there is no hidden timer thread. If the
    ///   owner never calls `flush_due` and no further `append` arrives, the last
    ///   records stay un-synced exactly as before. The bound is conditional on
    ///   the owner's loop driving `flush_due`.
    /// - **Loop period adds to the bound:** with an owner loop that calls
    ///   `flush_due` every `p` ticks, the worst-case age of an un-synced record
    ///   is `d + p` (+ the fsync's own latency, which is not counted).
    /// - **Young records may be lost:** a record younger than `d` that is below
    ///   the count/byte thresholds is *not* synced and is lost by a power
    ///   failure. That window is the whole point of group commit.
    /// - **Process crash vs power loss:** bytes written but not fsynced survive a
    ///   process crash (they are in the OS page cache) and are lost only by a
    ///   power loss / kernel panic. `max_delay` bounds the power-loss window.
    /// - **Clock:** the bound is only as good as the injected clock; a clock that
    ///   stalls or runs backwards stretches it (ages saturate at 0, never panic).
    ///
    /// `max_delay: None` is the **pre-G14 behaviour**: count/byte thresholds
    /// only, the idle-log hole is open, and the clock is never read.
    ///
    /// Default-ish numbers for a write-heavy log:
    /// - `max_records = 256`, `max_bytes = 1 MiB`, `max_delay = Some(50)` (50 ms).
    GroupCommit {
        max_records: u32,
        max_bytes: u64,
        /// Maximum age, in clock ticks (1 tick = 1 ms), of the oldest
        /// un-synced record. `None` = no time bound.
        max_delay: Option<u64>,
    },

    /// **Manual** — never `fsync` automatically. Caller is responsible for
    /// calling [`crate::Log::sync`] explicitly. Durability is the caller's
    /// problem until the next sync.
    Manual,
}

impl FsyncPolicy {
    /// `true` if this policy auto-fsyncs at all.
    pub fn auto_syncs(&self) -> bool {
        !matches!(self, FsyncPolicy::Manual)
    }

    /// The time bound, in ticks, if this policy has one.
    pub fn max_delay(&self) -> Option<u64> {
        match self {
            FsyncPolicy::GroupCommit { max_delay, .. } => *max_delay,
            _ => None,
        }
    }

    /// Default policy. Manual — the safest default: the caller must opt into
    /// either per-record or group-commit semantics. (Choosing Manual avoids
    /// surprising a caller who only wanted a fast in-memory append.)
    pub fn default_policy() -> Self {
        FsyncPolicy::Manual
    }
}

/// Test-only fault switch: each variant is a one-line edit to the real tracker
/// (or `Log::flush_due`) method it names. The G14 property checker runs the
/// same scenario with every variant; `None` must pass, every other variant
/// must be rejected. Compiled out of non-test builds.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mutation {
    /// The real code.
    None,
    /// `is_due` never reports due: the delay is ignored.
    DelayIgnored,
    /// The age anchor is re-stamped on every append (clock of the most recent
    /// append) instead of kept at the oldest un-synced append.
    AnchorIsLastAppend,
    /// `Log::flush_due` syncs but does not reset the tracker.
    FlushDueForgetsReset,
}

/// Tracker that knows when the active group must close, per the policy. The
/// `Log` impl holds one of these and updates it after every append.
///
/// All state is `u32` / `u64`, integer-only. Time enters only as a `now: u64`
/// argument — the tracker never reads a clock.
pub struct GroupTracker {
    records_in_group: u32,
    bytes_in_group: u64,
    max_records: u32,
    max_bytes: u64,
    max_delay: Option<u64>,
    /// Tick of the first append after the last sync; `None` when nothing is
    /// pending (or when the policy has no time bound).
    oldest_unsynced: Option<u64>,
    #[cfg(test)]
    pub(crate) mutation: Mutation,
}

impl GroupTracker {
    pub fn new(policy: FsyncPolicy) -> Self {
        let (max_records, max_bytes, max_delay) = match policy {
            FsyncPolicy::GroupCommit {
                max_records,
                max_bytes,
                max_delay,
            } => (max_records, max_bytes, max_delay),
            // EveryRecord: close after the first append. max_bytes is set to
            // u64::MAX so the byte count is irrelevant — only max_records=1
            // matters.
            FsyncPolicy::EveryRecord => (1, u64::MAX, None),
            // Manual: never auto-close.
            FsyncPolicy::Manual => (u32::MAX, u64::MAX, None),
        };
        Self {
            records_in_group: 0,
            bytes_in_group: 0,
            max_records,
            max_bytes,
            max_delay,
            oldest_unsynced: None,
            #[cfg(test)]
            mutation: Mutation::None,
        }
    }

    /// `true` if the policy has a time bound (so the owner must supply ticks).
    pub fn has_delay_bound(&self) -> bool {
        self.max_delay.is_some()
    }

    /// Record an append of `bytes`; return `true` if the group should close
    /// (caller must `sync` and reset).
    pub fn record_append(&mut self, bytes: u64) -> bool {
        self.records_in_group = self.records_in_group.saturating_add(1);
        self.bytes_in_group = self.bytes_in_group.saturating_add(bytes);
        self.should_close()
    }

    /// Note that an append happened at tick `now`. Only the **first** append
    /// after a sync sets the anchor: the bound is on the *oldest* un-synced
    /// record, so later appends must not move it. No-op without a time bound.
    pub fn note_append_time(&mut self, now: u64) {
        if self.max_delay.is_none() {
            return;
        }
        #[cfg(test)]
        if self.mutation == Mutation::AnchorIsLastAppend {
            self.oldest_unsynced = Some(now);
            return;
        }
        if self.oldest_unsynced.is_none() {
            self.oldest_unsynced = Some(now);
        }
    }

    pub fn should_close(&self) -> bool {
        self.records_in_group >= self.max_records || self.bytes_in_group >= self.max_bytes
    }

    /// `true` if the oldest un-synced record is at least `max_delay` ticks old
    /// at tick `now`. `false` when nothing is pending or there is no bound.
    pub fn is_due(&self, now: u64) -> bool {
        #[cfg(test)]
        if self.mutation == Mutation::DelayIgnored {
            return false;
        }
        match (self.max_delay, self.oldest_unsynced) {
            (Some(d), Some(t0)) => now.saturating_sub(t0) >= d,
            _ => false,
        }
    }

    /// Ticks until the oldest un-synced record becomes due (`Some(0)` = due
    /// now), or `None` if nothing is pending / no bound. For an owner loop that
    /// wants to sleep exactly until the next deadline.
    pub fn due_in(&self, now: u64) -> Option<u64> {
        match (self.max_delay, self.oldest_unsynced) {
            (Some(d), Some(t0)) => Some(d.saturating_sub(now.saturating_sub(t0))),
            _ => None,
        }
    }

    /// Records appended since the last sync, as counted by the group (only
    /// counted for `GroupCommit`).
    pub fn pending_records(&self) -> u32 {
        self.records_in_group
    }

    /// Tick of the oldest un-synced append, if the policy has a time bound and
    /// something is pending.
    pub fn oldest_unsynced(&self) -> Option<u64> {
        self.oldest_unsynced
    }

    pub fn reset(&mut self) {
        self.records_in_group = 0;
        self.bytes_in_group = 0;
        self.oldest_unsynced = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GC: FsyncPolicy = FsyncPolicy::GroupCommit {
        max_records: 1000,
        max_bytes: u64::MAX,
        max_delay: Some(10),
    };

    #[test]
    fn every_record_closes_after_one() {
        let mut t = GroupTracker::new(FsyncPolicy::EveryRecord);
        assert!(!t.should_close());
        assert!(
            t.record_append(100),
            "EveryRecord must close after the first append"
        );
    }

    #[test]
    fn group_commit_records_count() {
        let mut t = GroupTracker::new(FsyncPolicy::GroupCommit {
            max_records: 3,
            max_bytes: 1024,
            max_delay: None,
        });
        assert!(!t.record_append(10));
        assert!(!t.record_append(10));
        assert!(t.record_append(10), "third record closes the group of 3");
        t.reset();
        assert!(!t.should_close());
    }

    #[test]
    fn group_commit_bytes_count() {
        let mut t = GroupTracker::new(FsyncPolicy::GroupCommit {
            max_records: 1000,
            max_bytes: 100,
            max_delay: None,
        });
        assert!(!t.record_append(50));
        assert!(t.record_append(60), "110 bytes >= 100 closes the group");
    }

    #[test]
    fn manual_never_auto_closes() {
        let mut t = GroupTracker::new(FsyncPolicy::Manual);
        for _ in 0..10_000 {
            assert!(!t.record_append(1024));
        }
    }

    #[test]
    fn delay_boundary_is_inclusive_and_anchored_on_the_first_append() {
        let mut t = GroupTracker::new(GC);
        assert!(!t.is_due(1_000), "nothing pending is never due");
        t.record_append(1);
        t.note_append_time(100);
        t.record_append(1);
        t.note_append_time(105); // must NOT move the anchor
        assert_eq!(t.oldest_unsynced(), Some(100));
        assert!(!t.is_due(109), "age 9 < 10");
        assert!(t.is_due(110), "age 10 >= 10");
        assert_eq!(t.due_in(104), Some(6));
        assert_eq!(t.due_in(110), Some(0));
        assert_eq!(t.due_in(500), Some(0));
        t.reset();
        assert_eq!(t.oldest_unsynced(), None);
        assert_eq!(t.due_in(500), None);
        assert!(!t.is_due(500));
    }

    #[test]
    fn a_backwards_clock_makes_records_look_younger_and_never_panics() {
        let mut t = GroupTracker::new(GC);
        t.record_append(1);
        t.note_append_time(100);
        assert!(!t.is_due(5), "now < anchor saturates to age 0");
        assert_eq!(t.due_in(5), Some(10));
    }

    #[test]
    fn no_delay_bound_means_no_clock_state() {
        let mut t = GroupTracker::new(FsyncPolicy::GroupCommit {
            max_records: 10,
            max_bytes: 1024,
            max_delay: None,
        });
        assert!(!t.has_delay_bound());
        t.record_append(1);
        t.note_append_time(7);
        assert_eq!(t.oldest_unsynced(), None);
        assert!(!t.is_due(u64::MAX));
    }
}

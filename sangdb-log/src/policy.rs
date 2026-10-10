//! Fsync policy — when does an `append` call guarantee that bytes are durably
//! committed to stable storage?
//!
//! Three modes, each with a documented durability guarantee in rustdoc. The
//! `Log` impl consults the policy after each `append` (and on flush/explicit
//! sync). The policy itself is a small enum, no closures — Aeneas-extractable.

/// When an append returns to the caller, how durable is the record on disk?
///
/// **Durability guarantee** is stated in terms of what survives a process crash
/// (the OS may still buffer writes in page cache) AND a power loss / kernel
/// panic (the disk itself must have the bytes — the only way to know this is
/// `fsync`/`fdatasync`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsyncPolicy {
    /// **EveryRecord** — `fsync`/`fdatasync` after every append. The strongest
    /// guarantee: every record returned by `append` is durable through a power
    /// loss. Cost: one fsync per record.
    EveryRecord,

    /// **GroupCommit** — `fsync` after `max_records` appends OR after
    /// `max_bytes` appended (whichever first). Records returned by `append` are
    /// durable only once the group closes — a crash mid-group may lose any
    /// un-synced records in the current group.
    ///
    /// Default-ish numbers for a write-heavy log:
    /// - `max_records = 256`, `max_bytes = 1 MiB` — modest latency cost,
    ///   durable on the order of one fsync per 256 records.
    GroupCommit {
        max_records: u32,
        max_bytes: u64,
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

    /// Default policy. Manual — the safest default: the caller must opt into
    /// either per-record or group-commit semantics. (Choosing Manual avoids
    /// surprising a caller who only wanted a fast in-memory append.)
    pub fn default_policy() -> Self {
        FsyncPolicy::Manual
    }
}

/// Tracker that knows when the active group must close, per the policy. The
/// `Log` impl holds one of these and updates it after every append.
///
/// The active-group counters are `u32` / `u64`, integer-only.
pub struct GroupTracker {
    records_in_group: u32,
    bytes_in_group: u64,
    max_records: u32,
    max_bytes: u64,
}

impl GroupTracker {
    pub fn new(policy: FsyncPolicy) -> Self {
        let (max_records, max_bytes) = match policy {
            FsyncPolicy::GroupCommit { max_records, max_bytes } => (max_records, max_bytes),
            // EveryRecord: close after the first append. max_bytes is set to
            // u64::MAX so the byte count is irrelevant — only max_records=1
            // matters.
            FsyncPolicy::EveryRecord => (1, u64::MAX),
            // Manual: never auto-close.
            FsyncPolicy::Manual => (u32::MAX, u64::MAX),
        };
        Self { records_in_group: 0, bytes_in_group: 0, max_records, max_bytes }
    }

    /// Record an append of `bytes`; return `true` if the group should close
    /// (caller must `sync` and reset).
    pub fn record_append(&mut self, bytes: u64) -> bool {
        self.records_in_group = self.records_in_group.saturating_add(1);
        self.bytes_in_group = self.bytes_in_group.saturating_add(bytes);
        self.should_close()
    }

    pub fn should_close(&self) -> bool {
        self.records_in_group >= self.max_records || self.bytes_in_group >= self.max_bytes
    }

    pub fn reset(&mut self) {
        self.records_in_group = 0;
        self.bytes_in_group = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_closes_after_one() {
        let mut t = GroupTracker::new(FsyncPolicy::EveryRecord);
        assert!(!t.should_close());
        assert!(t.record_append(100), "EveryRecord must close after the first append");
    }

    #[test]
    fn group_commit_records_count() {
        let mut t = GroupTracker::new(FsyncPolicy::GroupCommit {
            max_records: 3,
            max_bytes: 1024,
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
}
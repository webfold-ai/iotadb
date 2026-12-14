//! An in-memory [`Storage`], for the deterministic tests and for the simulator.
//!
//! It is the same contract as the durable one — same methods, same answers — so the tests that
//! drive it exercise the core's logic rather than a shortcut through it.

use std::io;

use crate::core::Storage;
use crate::types::{Entry, LogIndex, NodeId, Snapshot, Term};

/// A storage that keeps everything in memory.
#[derive(Clone, Debug, Default)]
pub struct MemStorage {
    entries: Vec<Entry>,
    snapshot: Option<Snapshot>,
    term: Term,
    voted_for: Option<NodeId>,
}

impl MemStorage {
    /// An empty storage.
    #[must_use]
    pub fn new() -> MemStorage {
        MemStorage::default()
    }

    /// The entries, oldest first. A test reads them directly, so it can check the log without
    /// going through the core.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The snapshot, if there is one.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }

    /// The persisted term.
    #[must_use]
    pub fn term(&self) -> Term {
        self.term
    }

    /// The persisted vote.
    #[must_use]
    pub fn voted_for(&self) -> Option<NodeId> {
        self.voted_for
    }
}

impl Storage for MemStorage {
    fn last_log_index(&self) -> LogIndex {
        match self.entries.last() {
            Some(e) => e.index,
            None => self.snapshot.as_ref().map_or(0, |s| s.last_included_index),
        }
    }

    fn last_log_term(&self) -> Term {
        match self.entries.last() {
            Some(e) => e.term,
            None => self.snapshot.as_ref().map_or(0, |s| s.last_included_term),
        }
    }

    fn first_log_index(&self) -> LogIndex {
        match self.entries.first() {
            Some(e) => e.index,
            None => self
                .snapshot
                .as_ref()
                .map_or(1, |s| s.last_included_index + 1),
        }
    }

    fn term_at(&self, index: LogIndex) -> Option<Term> {
        if index == 0 {
            return Some(0);
        }
        if let Some(s) = &self.snapshot {
            if index == s.last_included_index {
                return Some(s.last_included_term);
            }
            if index < s.last_included_index {
                return None;
            }
        }
        self.entries
            .iter()
            .find(|e| e.index == index)
            .map(|e| e.term)
    }

    fn entries_from(&self, from: LogIndex, max: usize) -> io::Result<Vec<Entry>> {
        Ok(self
            .entries
            .iter()
            .filter(|e| e.index >= from)
            .take(max)
            .cloned()
            .collect())
    }

    fn append(&mut self, entries: &[Entry]) -> io::Result<()> {
        for entry in entries {
            if let Some(last) = self.entries.last() {
                if entry.index <= last.index {
                    // The caller must truncate first.
                    continue;
                }
            }
            self.entries.push(entry.clone());
        }
        Ok(())
    }

    fn truncate_from(&mut self, index: LogIndex) -> io::Result<()> {
        self.entries.retain(|e| e.index < index);
        Ok(())
    }

    fn snapshot(&self) -> Option<Snapshot> {
        self.snapshot.clone()
    }

    fn take_snapshot(&mut self, upto: LogIndex, data: String) -> io::Result<Snapshot> {
        let last_included_term = self.term_at(upto).unwrap_or(0);
        let snapshot = Snapshot {
            last_included_index: upto,
            last_included_term,
            data,
        };
        self.entries.retain(|e| e.index > upto);
        self.snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }

    fn restore(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        self.snapshot = Some(snapshot.clone());
        self.entries.clear();
        self.term = snapshot.last_included_term;
        Ok(())
    }

    fn save_state(&mut self, term: Term, voted_for: Option<NodeId>) -> io::Result<()> {
        self.term = term;
        self.voted_for = voted_for;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: LogIndex, term: Term) -> Entry {
        Entry {
            index,
            term,
            command: "N\t\n".to_string(),
        }
    }

    #[test]
    fn the_log_is_a_prefix_after_a_truncation() {
        let mut s = MemStorage::new();
        s.append(&[entry(1, 1), entry(2, 1), entry(3, 2)])
            .expect("append");
        s.truncate_from(3).expect("truncate");
        assert_eq!(s.last_log_index(), 2);
        assert_eq!(s.entries().len(), 2);
    }

    #[test]
    fn a_snapshot_covers_the_entries_it_includes() {
        let mut s = MemStorage::new();
        s.append(&[entry(1, 1), entry(2, 1), entry(3, 1)])
            .expect("append");
        let snap = s
            .take_snapshot(2, "S\tk\tv\n".to_string())
            .expect("snapshot");
        assert_eq!(snap.last_included_index, 2);
        assert_eq!(s.last_log_index(), 3);
        assert_eq!(s.first_log_index(), 3);
        assert_eq!(s.term_at(2), Some(1));
        assert_eq!(s.term_at(1), None);
    }

    #[test]
    fn a_restored_snapshot_resets_the_log() {
        let mut s = MemStorage::new();
        s.append(&[entry(1, 1)]).expect("append");
        let snap = Snapshot {
            last_included_index: 7,
            last_included_term: 3,
            data: String::new(),
        };
        s.restore(&snap).expect("restore");
        assert_eq!(s.last_log_index(), 7);
        assert_eq!(s.last_log_term(), 3);
        assert_eq!(s.first_log_index(), 8);
    }
}

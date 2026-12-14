//! The durable side of a node: the replicated log, the snapshot and the persistent term/vote.
//!
//! # The layout
//!
//! ```text
//! <dir>/raft.log        the replicated log — the house journal (iotadb-log), CRC framed
//! <dir>/raft-state      the term and the vote
//! <dir>/raft-snapshot   the state machine's snapshot
//! ```
//!
//! The replicated log is `iotadb-log`, not a second journal: the same CRC framing, the same
//! fsync policies, the same recovery scan. Its records are text, so the file can be read with
//! `cat`:
//!
//! ```text
//! <index>\t<term>\t<command>
//! ```
//!
//! where `<command>` is one `.kvlog` line (`S\t{key}\t{value}\n`). The index and the term are
//! the first two fields; the command is the rest, tabs and all.
//!
//! # Durability
//!
//! Every file this module writes is written the same way: a temporary file, `fsync`, `rename`
//! over the target, then an `fsync` of the directory. A crash therefore leaves either the old
//! file or the new one, never a mixture — the same contract `iotadb-log`'s own compaction
//! states.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use iotadb_log::compact::compact_file;
use iotadb_log::frame::build_record;
use iotadb_log::log::{Log, Offset, RecoveryReport};
use iotadb_log::policy::FsyncPolicy;
use iotadb_log::writer::FileWriter;

use crate::core::Storage;
use crate::types::{Entry, LogIndex, NodeId, Snapshot, Term};

/// The file name of the replicated log.
pub const LOG_FILE: &str = "raft.log";
/// The file name of the persistent term and vote.
pub const STATE_FILE: &str = "raft-state";
/// The file name of the snapshot.
pub const SNAPSHOT_FILE: &str = "raft-snapshot";

/// The durable storage of a node.
///
/// The log is mirrored in memory (`entries`) so that the reads the consensus core does — the
/// term at an index, the entries from an index — do not walk the file every time. The file is
/// the durable copy; the mirror is rebuilt from it on open, and every mutation writes the file
/// first.
pub struct DiskStorage {
    dir: PathBuf,
    log_path: PathBuf,
    log: Log<FileWriter>,
    entries: Vec<Entry>,
    snapshot: Option<Snapshot>,
    term: Term,
    voted_for: Option<NodeId>,
}

impl DiskStorage {
    /// Open (or create) the storage in `dir`.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<(DiskStorage, RecoveryReport)> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let log_path = dir.join(LOG_FILE);
        let (log, report) = Log::open(
            FileWriter::open_append(&log_path)?,
            log_path.clone(),
            FsyncPolicy::EveryRecord,
        )?;
        let (term, voted_for) = read_state(&dir.join(STATE_FILE))?;
        let snapshot = read_snapshot(&dir.join(SNAPSHOT_FILE))?;
        let mut storage = DiskStorage {
            dir,
            log_path,
            log,
            entries: Vec::new(),
            snapshot,
            term,
            voted_for,
        };
        storage.entries = storage.read_entries()?;
        Ok((storage, report))
    }

    /// The directory this storage lives in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The persisted term.
    pub fn term(&self) -> Term {
        self.term
    }

    /// The persisted vote.
    pub fn voted_for(&self) -> Option<NodeId> {
        self.voted_for
    }

    /// Read every entry from the log file.
    fn read_entries(&self) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        for r in self.log.read_from(0) {
            let rec = r.map_err(|e| io::Error::other(e.to_string()))?;
            let entry = decode_entry(&rec.payload).ok_or_else(|| {
                io::Error::other("the log holds a record that is not an entry".to_string())
            })?;
            out.push(entry);
        }
        Ok(out)
    }

    /// Every entry in the log, with the byte offset it sits at.
    fn records_with_offsets(&self) -> io::Result<Vec<(Offset, Entry)>> {
        let mut out = Vec::new();
        for r in self.log.read_from(0) {
            let rec = r.map_err(|e| io::Error::other(e.to_string()))?;
            let entry = decode_entry(&rec.payload).ok_or_else(|| {
                io::Error::other("the log holds a record that is not an entry".to_string())
            })?;
            out.push((rec.offset, entry));
        }
        Ok(out)
    }

    /// Rewrite the log so that it holds exactly `keep`, atomically.
    ///
    /// The house compaction (`iotadb-log`'s `compact_file`) writes one record first and then
    /// copies a list of live records, so the first kept record is the one it writes itself and
    /// the rest are copied by offset. That is exactly this operation.
    fn rewrite(&mut self, keep: &[Entry]) -> io::Result<()> {
        if keep.is_empty() {
            // Nothing to keep: the log becomes empty. `compact_file` always writes one record,
            // so the empty case is written directly — with the same temp/fsync/rename dance.
            let tmp = self.log_path.with_extension("empty.tmp");
            {
                let f = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&tmp)?;
                f.sync_all()?;
            }
            fs::rename(&tmp, &self.log_path)?;
            sync_dir(&self.dir)?;
        } else {
            let records = self.records_with_offsets()?;
            let first = keep[0].index;
            let last = keep[keep.len() - 1].index;
            let mut offsets = Vec::new();
            let mut first_payload = None;
            for (offset, entry) in &records {
                if entry.index < first || entry.index > last {
                    continue;
                }
                if first_payload.is_none() {
                    first_payload = Some(encode_entry(entry));
                } else {
                    offsets.push(*offset);
                }
            }
            let snapshot = first_payload.unwrap_or_default();
            compact_file(&self.log_path, &snapshot, &offsets)?;
        }
        // Reopen on the rewritten file.
        let (log, _) = Log::open(
            FileWriter::open_append(&self.log_path)?,
            self.log_path.clone(),
            FsyncPolicy::EveryRecord,
        )?;
        self.log = log;
        self.entries = keep.to_vec();
        Ok(())
    }
}

impl Storage for DiskStorage {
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
        self.snapshot
            .as_ref()
            .map_or(1, |s| s.last_included_index + 1)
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
            let payload = encode_entry(entry);
            // `Log::append` takes one payload at a time; the fsync policy is `EveryRecord`, so
            // each entry is durable before the next one is written.
            self.log
                .append(&payload)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.entries.push(entry.clone());
        }
        Ok(())
    }

    fn truncate_from(&mut self, index: LogIndex) -> io::Result<()> {
        let keep: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| e.index < index)
            .cloned()
            .collect();
        self.rewrite(&keep)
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
        let text = serde_json::to_string(&snapshot)
            .map_err(|e| io::Error::other(format!("the snapshot cannot be written: {e}")))?;
        write_atomic(&self.dir.join(SNAPSHOT_FILE), text.as_bytes())?;
        self.snapshot = Some(snapshot.clone());
        let keep: Vec<Entry> = self
            .entries
            .iter()
            .filter(|e| e.index > upto)
            .cloned()
            .collect();
        self.rewrite(&keep)?;
        Ok(snapshot)
    }

    fn restore(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        let text = serde_json::to_string(snapshot)
            .map_err(|e| io::Error::other(format!("the snapshot cannot be written: {e}")))?;
        write_atomic(&self.dir.join(SNAPSHOT_FILE), text.as_bytes())?;
        self.snapshot = Some(snapshot.clone());
        self.rewrite(&[])
    }

    fn save_state(&mut self, term: Term, voted_for: Option<NodeId>) -> io::Result<()> {
        let text = format!(
            "term={term}\nvoted_for={}\n",
            voted_for.map_or_else(|| "-".to_string(), |v| v.to_string())
        );
        write_atomic(&self.dir.join(STATE_FILE), text.as_bytes())?;
        self.term = term;
        self.voted_for = voted_for;
        Ok(())
    }
}

/// The record payload of an entry: `<index>\t<term>\t<command>`.
#[must_use]
pub fn encode_entry(entry: &Entry) -> Vec<u8> {
    format!("{}\t{}\t{}", entry.index, entry.term, entry.command).into_bytes()
}

/// Parse a record payload.
#[must_use]
pub fn decode_entry(payload: &[u8]) -> Option<Entry> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut parts = text.splitn(3, '\t');
    let index: LogIndex = parts.next()?.parse().ok()?;
    let term: Term = parts.next()?.parse().ok()?;
    let command = parts.next()?;
    Some(Entry {
        index,
        term,
        command: command.to_string(),
    })
}

/// Write a file atomically: temp, fsync, rename, fsync the directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_dir(dir)
}

/// `fsync` a directory, so the renames in it survive a crash.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir) {
        Ok(f) => f.sync_all(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Read the persisted term and vote.
fn read_state(path: &Path) -> io::Result<(Term, Option<NodeId>)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok((0, None));
    };
    let mut term = 0;
    let mut voted_for = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("term=") {
            term = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("voted_for=") {
            let rest = rest.trim();
            if rest != "-" {
                voted_for = rest.parse().ok();
            }
        }
    }
    Ok((term, voted_for))
}

/// Read the persisted snapshot.
fn read_snapshot(path: &Path) -> io::Result<Option<Snapshot>> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Snapshot>(&text) {
        Ok(s) => Ok(Some(s)),
        Err(e) => Err(io::Error::other(format!(
            "the stored snapshot is not readable: {e}"
        ))),
    }
}

/// Build a record's bytes — used by the tests and by anything that writes the log directly.
#[must_use]
pub fn frame_bytes(offset: u64, payload: &[u8]) -> Vec<u8> {
    build_record(offset, payload).encode()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: LogIndex, term: Term, command: &str) -> Entry {
        Entry {
            index,
            term,
            command: command.to_string(),
        }
    }

    #[test]
    fn an_entry_round_trips_through_its_payload() {
        let e = entry(7, 3, "S\tkey\tvalue\n");
        let bytes = encode_entry(&e);
        assert_eq!(decode_entry(&bytes), Some(e));
    }

    #[test]
    fn the_log_survives_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let (mut s, _) = DiskStorage::open(dir.path()).expect("open");
            s.append(&[entry(1, 1, "S\tk\tv\n"), entry(2, 1, "S\tk2\tv2\n")])
                .expect("append");
            s.save_state(4, Some(2)).expect("state");
        }
        let (s, _) = DiskStorage::open(dir.path()).expect("reopen");
        assert_eq!(s.last_log_index(), 2);
        assert_eq!(s.term(), 4);
        assert_eq!(s.voted_for(), Some(2));
        let entries = s.entries_from(1, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].command, "S\tk2\tv2\n");
    }

    #[test]
    fn a_truncation_keeps_the_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut s, _) = DiskStorage::open(dir.path()).expect("open");
        s.append(&[
            entry(1, 1, "S\ta\t1\n"),
            entry(2, 1, "S\tb\t2\n"),
            entry(3, 2, "S\tc\t3\n"),
        ])
        .expect("append");
        s.truncate_from(3).expect("truncate");
        assert_eq!(s.last_log_index(), 2);
        let entries = s.entries_from(1, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "S\ta\t1\n");
    }

    #[test]
    fn a_snapshot_drops_the_entries_it_covers_and_survives_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let (mut s, _) = DiskStorage::open(dir.path()).expect("open");
            s.append(&[entry(1, 1, "S\ta\t1\n"), entry(2, 1, "S\tb\t2\n")])
                .expect("append");
            let snap = s
                .take_snapshot(1, "S\ta\t1\n".to_string())
                .expect("snapshot");
            assert_eq!(snap.last_included_index, 1);
            assert_eq!(s.last_log_index(), 2);
        }
        let (s, _) = DiskStorage::open(dir.path()).expect("reopen");
        let snap = s.snapshot().expect("the snapshot survived");
        assert_eq!(snap.last_included_index, 1);
        assert_eq!(s.first_log_index(), 2);
    }

    #[test]
    fn a_restored_snapshot_empties_the_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut s, _) = DiskStorage::open(dir.path()).expect("open");
        s.append(&[entry(1, 1, "S\ta\t1\n")]).expect("append");
        let snap = Snapshot {
            last_included_index: 5,
            last_included_term: 2,
            data: "S\ta\t1\n".to_string(),
        };
        s.restore(&snap).expect("restore");
        assert_eq!(s.last_log_index(), 5);
        assert_eq!(s.first_log_index(), 6);
        assert_eq!(s.entries_from(1, 10).expect("entries").len(), 0);
    }
}

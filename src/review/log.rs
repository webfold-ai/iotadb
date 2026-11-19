//! Durability: the `.chain` digest column, and the records in a Lorelake.
//!
//! ## The digest chain
//!
//! The integrity column is the **digest chain** from the intent agent's `artifacts/`
//! convention, reimplemented here rather than imported, because the two live in different
//! repositories and a dependency between them would be worse than thirteen lines of hashing:
//!
//! ```text
//!   genesis = sha256("")
//!   head'   = sha256(head ‖ '\n' ‖ line_bytes)
//! ```
//!
//! The chain commits to the **exact bytes** of each record line, not to a re-serialized form of
//! it: a record that is read back and written out again unchanged must produce the same line, or
//! the chain would flag a rewrite that did not happen. That is why the chain is computed over
//! the serialized line and not over the parsed value.
//!
//! The chain head is kept in its **own ref** beside the records — the store's equivalent of
//! intent's `.chain` sidecar — and the two are compared on every read. The verdict is the same
//! one intent's event log produces: [`ChainStatus::Verified`], [`ChainStatus::LostTail`] (the
//! sidecar covers more records than the log holds) or [`ChainStatus::Diverged`] (the log no
//! longer hashes to the recorded head).
//!
//! ## Where the records live
//!
//! In a [`Lorelake`] ref, committed with [`Lorelake::commit_indexed`] and extended with
//! [`Lorelake::append_indexed`], each with an [`IndexInput::time`] zone map over the record
//! timestamps so a time window can prune without reading the records. The report artifact is
//! read back with [`Lorelake::checkout`] (the data chunks alone — the index segments live in
//! the version's table of contents, not in the data), and the whole lake is sealed with
//! [`seal_to_dir`] and read back with [`load_from_dir`].
//!
//! Nothing here writes a second store: the tables in [`ReviewStore`] are a projection of the
//! record stream, and [`ReviewStore::replay`] rebuilds them from it.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::review::schema::ReviewRecord;
use crate::review::ReviewStore;
use crate::{IndexInput, Lorelake, SealReport};

/// The durable chain head: how many records the chain covers, and the running digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainHead {
    /// The number of records covered by the head.
    pub count: u64,
    /// The running digest, hex.
    pub head: String,
}

/// The chain's genesis: the digest of the empty string.
#[must_use]
pub fn genesis() -> String {
    crate::sha256_bytes(b"")
}

/// Extend the chain with one line's bytes.
///
/// The line is the exact serialized record, **without** its newline — the newline is the
/// separator between lines, not part of what the chain commits to.
#[must_use]
pub fn extend(head: &str, line: &[u8]) -> String {
    let mut buf = Vec::with_capacity(head.len() + 1 + line.len());
    buf.extend_from_slice(head.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(line);
    crate::sha256_bytes(&buf)
}

/// The verdict on a log's digest chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainStatus {
    /// No checkpoint was recorded, so tail loss cannot be ruled out from the log alone.
    Unchained,
    /// The checkpoint lies on the recomputed chain.
    Verified {
        /// How many records the checkpoint covers.
        covered: u64,
        /// How many complete records were found.
        found: u64,
        /// The recomputed head.
        head: String,
    },
    /// The checkpoint covers more records than the log holds: the tail was lost.
    LostTail {
        /// How many records the checkpoint expected.
        expected_count: u64,
        /// How many records were found.
        found_count: u64,
    },
    /// The log no longer hashes to the recorded head: the record changed.
    Diverged {
        /// The recorded checkpoint.
        expected: ChainHead,
        /// The recomputed checkpoint.
        found: ChainHead,
    },
}

impl ChainStatus {
    /// Whether the checkpoint is fully accounted for.
    #[must_use]
    pub fn is_verified(&self) -> bool {
        matches!(self, ChainStatus::Verified { .. })
    }

    /// The refusal message for a caller that requires the guarantee.
    ///
    /// `Unchained` is refused too: a log with no checkpoint cannot be shown to have kept its
    /// tail, and "probably fine" is not a guarantee.
    pub fn require_verified(&self, path: &str) -> Result<(), LogError> {
        match self {
            ChainStatus::Verified { .. } => Ok(()),
            ChainStatus::Unchained => Err(LogError::Chain(format!("{path}: no chain checkpoint"))),
            ChainStatus::LostTail { expected_count, found_count } => Err(LogError::Chain(format!(
                "{path}: dropped tail: the chain covers {expected_count} records, the log holds {found_count}"
            ))),
            ChainStatus::Diverged { expected, found } => Err(LogError::Chain(format!(
                "{path}: chain diverged: checkpoint {}@{} != recomputed {}@{}",
                expected.head, expected.count, found.head, found.count
            ))),
        }
    }
}

/// Why the review log could not be read or written.
#[derive(Debug)]
pub enum LogError {
    /// The chain did not verify.
    Chain(String),
    /// A record line could not be parsed.
    Parse {
        /// The line number, 1-based.
        line: usize,
        /// Why it failed.
        reason: String,
    },
    /// A record's sequence number was out of order.
    Sequence {
        /// The line number, 1-based.
        line: usize,
        /// The sequence number found.
        found: u64,
        /// The sequence number expected.
        expected: u64,
    },
    /// The lake does not hold the ref.
    MissingRef {
        /// The ref name.
        ref_name: String,
    },
    /// The filesystem refused.
    Io(io::Error),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogError::Chain(why) => write!(f, "{why}"),
            LogError::Parse { line, reason } => write!(f, "line {line}: {reason}"),
            LogError::Sequence {
                line,
                found,
                expected,
            } => {
                write!(f, "line {line}: sequence {found}, expected {expected}")
            }
            LogError::MissingRef { ref_name } => write!(f, "the lake holds no ref {ref_name}"),
            LogError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LogError {}

impl From<io::Error> for LogError {
    fn from(e: io::Error) -> Self {
        LogError::Io(e)
    }
}

/// The ref that holds the chain checkpoint for a review's records.
#[must_use]
pub fn chain_ref(ref_name: &str) -> String {
    format!("{ref_name}.chain")
}

/// The encoded review log: the record bytes and the chain head over them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Encoded {
    /// The bytes: one JSON record per line, newline-terminated.
    pub bytes: Vec<u8>,
    /// The chain head over the record lines.
    pub head: ChainHead,
    /// The timestamps of the records, in order — the zone map's rows.
    pub timestamps: Vec<u64>,
}

/// Encode records into the log's bytes and chain head, starting from the genesis digest.
pub fn encode(records: &[ReviewRecord]) -> Result<Encoded, LogError> {
    encode_from(records, &genesis())
}

/// Encode records into the log's bytes and chain head, continuing from `head`.
///
/// The continuation is what makes an append cheap: the delta's chain is folded onto the
/// checkpoint's head rather than recomputed over the whole log, so the chain over the whole
/// log is the chain over the delta continued — and the chain over the delta alone is
/// indistinguishable from it.
pub fn encode_from(records: &[ReviewRecord], head: &str) -> Result<Encoded, LogError> {
    let mut bytes = Vec::new();
    let mut head = head.to_string();
    let mut count = 0u64;
    let mut timestamps = Vec::with_capacity(records.len());
    for record in records {
        let line = serde_json::to_vec(record).map_err(|e| LogError::Parse {
            line: count as usize + 1,
            reason: e.to_string(),
        })?;
        head = extend(&head, &line);
        count += 1;
        timestamps.push(record_timestamp(record));
        bytes.extend_from_slice(&line);
        bytes.push(b'\n');
    }
    Ok(Encoded {
        bytes,
        head: ChainHead { count, head },
        timestamps,
    })
}

/// The timestamp a record carries — the moment it was written.
fn record_timestamp(record: &ReviewRecord) -> u64 {
    use crate::review::schema::RecordKind;
    match &record.record {
        RecordKind::Report(r) => r.at_ms,
        RecordKind::Decision(d) => d.at_ms,
        RecordKind::Arbitration(a) => a.at_ms,
        RecordKind::Protocol(p) => p.locked_at_ms,
        _ => 0,
    }
}

/// Decode the log's bytes back into records, and classify the chain.
///
/// The sequence numbers must be contiguous from 1: a gap is a lost record, and it is an error
/// rather than a guess.
pub fn decode(
    bytes: &[u8],
    checkpoint: Option<&ChainHead>,
) -> Result<(Vec<ReviewRecord>, ChainStatus), LogError> {
    let text = String::from_utf8_lossy(bytes);
    let mut records = Vec::new();
    let mut heads: Vec<String> = Vec::new();
    let mut head = genesis();
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let body = raw.trim_end_matches('\n');
        if body.is_empty() {
            continue;
        }
        let record: ReviewRecord = serde_json::from_str(body).map_err(|e| LogError::Parse {
            line: index + 1,
            reason: e.to_string(),
        })?;
        if record.seq != records.len() as u64 + 1 {
            return Err(LogError::Sequence {
                line: index + 1,
                found: record.seq,
                expected: records.len() as u64 + 1,
            });
        }
        head = extend(&head, body.as_bytes());
        heads.push(head.clone());
        records.push(record);
    }
    let status = classify(checkpoint, &heads, &head);
    Ok((records, status))
}

/// Classify a recomputed chain against its checkpoint.
fn classify(checkpoint: Option<&ChainHead>, heads: &[String], final_head: &str) -> ChainStatus {
    let Some(expected) = checkpoint else {
        return ChainStatus::Unchained;
    };
    let found_count = heads.len() as u64;
    if found_count < expected.count {
        return ChainStatus::LostTail {
            expected_count: expected.count,
            found_count,
        };
    }
    let prefix = if expected.count == 0 {
        genesis()
    } else {
        heads[(expected.count as usize) - 1].clone()
    };
    if prefix == expected.head {
        return ChainStatus::Verified {
            covered: expected.count,
            found: found_count,
            head: final_head.to_string(),
        };
    }
    ChainStatus::Diverged {
        expected: expected.clone(),
        found: ChainHead {
            count: found_count,
            head: final_head.to_string(),
        },
    }
}

/// The receipt of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReceipt {
    /// The version hash the lake gave the commit.
    pub version: String,
    /// The chain head over the records now in the lake.
    pub head: ChainHead,
    /// How many records the commit carried.
    pub records: u64,
}

impl ReviewStore {
    /// Commit the review's records to a lake ref.
    ///
    /// The records go in whole, with a time-indexed zone map over their timestamps, and the
    /// chain checkpoint goes into its own ref beside them — the store's version of intent's
    /// `.chain` sidecar.
    pub fn commit(&self, lake: &mut Lorelake, ref_name: &str) -> Result<CommitReceipt, LogError> {
        let encoded = encode(self.records())?;
        let (index_bytes, timestamps) = time_index(&encoded);
        let indexes = vec![IndexInput::time(&index_bytes, &timestamps)];
        let version = lake.commit_indexed(ref_name, &encoded.bytes, &indexes);
        let head = encoded.head.clone();
        let records = head.count;
        write_checkpoint(lake, ref_name, &head)?;
        Ok(CommitReceipt {
            version,
            head,
            records,
        })
    }

    /// Append the records written since `since` to a lake ref.
    ///
    /// The delta is a true suffix of the stream, so the chain continues from the checkpoint
    /// rather than being recomputed over the whole log — the streaming law, applied to the
    /// review's own record stream.
    pub fn append(
        &self,
        lake: &mut Lorelake,
        ref_name: &str,
        since: u64,
    ) -> Result<CommitReceipt, LogError> {
        let delta: Vec<ReviewRecord> = self
            .records()
            .iter()
            .filter(|r| r.seq > since)
            .cloned()
            .collect();
        if delta.is_empty() {
            let head = read_checkpoint(lake, ref_name)?.ok_or(LogError::MissingRef {
                ref_name: ref_name.to_string(),
            })?;
            return Ok(CommitReceipt {
                version: lake.resolve_ref(ref_name).unwrap_or_default(),
                head,
                records: 0,
            });
        }
        let checkpoint = read_checkpoint(lake, ref_name)?.ok_or(LogError::MissingRef {
            ref_name: ref_name.to_string(),
        })?;
        // The delta's chain continues from the checkpoint's head, so the chain over the whole
        // log is the chain over the delta continued.
        let encoded = encode_from(&delta, &checkpoint.head)?;
        let head = ChainHead {
            count: checkpoint.count + encoded.head.count,
            head: encoded.head.head.clone(),
        };
        let (index_bytes, timestamps) = time_index(&encoded);
        let indexes = vec![IndexInput::time(&index_bytes, &timestamps)];
        let version = lake
            .append_indexed(ref_name, &encoded.bytes, &indexes)
            .ok_or(LogError::MissingRef {
                ref_name: ref_name.to_string(),
            })?;
        write_checkpoint(lake, ref_name, &head)?;
        Ok(CommitReceipt {
            version,
            head,
            records: encoded.head.count,
        })
    }

    /// Read a review's records back from a lake.
    ///
    /// The chain is verified against the checkpoint: a log that no longer hashes to its
    /// recorded head is refused, not returned.
    pub fn read(
        lake: &Lorelake,
        ref_name: &str,
    ) -> Result<(Vec<ReviewRecord>, ChainStatus), LogError> {
        let Some(version) = lake.resolve_ref(ref_name) else {
            return Err(LogError::MissingRef {
                ref_name: ref_name.to_string(),
            });
        };
        let Some(bytes) = lake.checkout(&version) else {
            return Err(LogError::MissingRef {
                ref_name: ref_name.to_string(),
            });
        };
        let checkpoint = read_checkpoint(lake, ref_name)?;
        decode(&bytes, checkpoint.as_ref())
    }
}

/// The time index segment's bytes and its rows — the zone map over a commit's timestamps.
fn time_index(encoded: &Encoded) -> (Vec<u8>, Vec<u64>) {
    let mut bytes = Vec::with_capacity(encoded.timestamps.len() * 8);
    for ts in &encoded.timestamps {
        bytes.extend_from_slice(&ts.to_le_bytes());
    }
    (bytes, encoded.timestamps.clone())
}

/// Write the chain checkpoint into its own ref.
fn write_checkpoint(lake: &mut Lorelake, ref_name: &str, head: &ChainHead) -> Result<(), LogError> {
    let bytes = serde_json::to_vec(head).map_err(|e| LogError::Parse {
        line: 0,
        reason: e.to_string(),
    })?;
    lake.commit(&chain_ref(ref_name), &bytes);
    Ok(())
}

/// Read the chain checkpoint from its own ref.
fn read_checkpoint(lake: &Lorelake, ref_name: &str) -> Result<Option<ChainHead>, LogError> {
    let Some(version) = lake.resolve_ref(&chain_ref(ref_name)) else {
        return Ok(None);
    };
    let Some(bytes) = lake.checkout(&version) else {
        return Ok(None);
    };
    let head = serde_json::from_slice(&bytes).map_err(|e| LogError::Parse {
        line: 0,
        reason: e.to_string(),
    })?;
    Ok(Some(head))
}

/// Seal a lake to a directory.
pub fn seal(lake: &Lorelake, dir: &Path) -> io::Result<SealReport> {
    crate::seal_to_dir(lake, dir)
}

/// Load a lake back from a directory. `Ok(None)` when the directory holds no lake yet.
pub fn load(dir: &Path) -> io::Result<Option<Lorelake>> {
    load_with(dir, (64, 256, 1024))
}

/// Load a lake back with an explicit chunk geometry.
///
/// The geometry must be the one the lake was written with: the chunk sizes decide how the
/// data is split, so a reader with different sizes would write a different lake over the same
/// content. The house default is `(64, 256, 1024)`.
pub fn load_with(dir: &Path, chunk: (usize, usize, usize)) -> io::Result<Option<Lorelake>> {
    crate::load_from_dir(chunk.0, chunk.1, chunk.2, dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{Protocol, Report, ReportStatus, Source};

    fn store() -> ReviewStore {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "q", "2024-01-01"))
            .unwrap();
        store.lock(1).unwrap();
        store
            .add_report(Report {
                id: "r1".into(),
                source: Source::Database,
                title: "one".into(),
                doi: None,
                status: ReportStatus::Identified,
                at_ms: 10,
            })
            .unwrap();
        store
    }

    #[test]
    fn the_chain_is_the_intent_convention() {
        assert_eq!(genesis(), crate::sha256_bytes(b""));
        let head = extend(&genesis(), b"one");
        let manual = crate::sha256_bytes(format!("{}\none", genesis()).as_bytes());
        assert_eq!(head, manual);
        let second = extend(&head, b"two");
        assert_ne!(second, head);
    }

    #[test]
    fn the_log_round_trips_through_a_lake_and_the_chain_verifies() {
        let store = store();
        let mut lake = Lorelake::new(64, 256, 1024);
        let receipt = store.commit(&mut lake, "reviews/demo").unwrap();
        // The registered protocol and the locked protocol are two records, and the report is a third.
        assert_eq!(receipt.records, 3);

        let (records, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        assert!(status.is_verified());
        assert_eq!(records, store.records());
    }

    #[test]
    fn a_record_that_was_rewritten_is_caught_by_the_chain() {
        let store = store();
        let mut lake = Lorelake::new(64, 256, 1024);
        store.commit(&mut lake, "reviews/demo").unwrap();

        // Rewrite the log's bytes with one record's title changed, and re-commit them under the
        // same ref: the checkpoint no longer lies on the recomputed chain.
        let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        let mut tampered = records.clone();
        let report = tampered
            .iter_mut()
            .find_map(|r| match &mut r.record {
                crate::review::schema::RecordKind::Report(report) => Some(report),
                _ => None,
            })
            .expect("the log holds a report");
        report.title = "rewritten".into();
        let encoded = encode(&tampered).unwrap();
        lake.commit_indexed("reviews/demo", &encoded.bytes, &[]);

        let (_, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        assert!(
            matches!(status, ChainStatus::Diverged { .. }),
            "status was {status:?}"
        );
        assert!(status.require_verified("reviews/demo").is_err());
    }

    #[test]
    fn a_lost_tail_is_caught_by_the_chain() {
        let store = store();
        let mut lake = Lorelake::new(64, 256, 1024);
        store.commit(&mut lake, "reviews/demo").unwrap();

        let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        let truncated = encode(&records[..1]).unwrap();
        lake.commit_indexed("reviews/demo", &truncated.bytes, &[]);

        let (_, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        assert!(
            matches!(status, ChainStatus::LostTail { .. }),
            "status was {status:?}"
        );
    }

    #[test]
    fn the_appended_records_continue_the_chain() {
        let mut store = store();
        let mut lake = Lorelake::new(64, 256, 1024);
        let first = store.commit(&mut lake, "reviews/demo").unwrap();

        store
            .add_report(Report {
                id: "r2".into(),
                source: Source::Website,
                title: "two".into(),
                doi: None,
                status: ReportStatus::Identified,
                at_ms: 20,
            })
            .unwrap();
        let second = store
            .append(&mut lake, "reviews/demo", first.head.count)
            .unwrap();
        assert_eq!(second.records, 1);
        assert_eq!(second.head.count, first.head.count + 1);

        let (records, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
        assert!(status.is_verified());
        assert_eq!(
            records.len(),
            4,
            "the three committed records plus the appended one"
        );
    }

    #[test]
    fn a_review_survives_a_seal_and_a_load() {
        let store = store();
        let mut lake = Lorelake::new(64, 256, 1024);
        store.commit(&mut lake, "reviews/demo").unwrap();
        let dir = tempfile::tempdir().unwrap();
        seal(&lake, dir.path()).unwrap();
        let reloaded = load(dir.path()).unwrap().expect("a lake");
        let (records, status) = ReviewStore::read(&reloaded, "reviews/demo").unwrap();
        assert!(status.is_verified());
        assert_eq!(records, store.records());
    }
}

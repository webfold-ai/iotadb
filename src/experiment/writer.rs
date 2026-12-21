//! The one writer: four formats in, one record out, durable before the acknowledgement.
//!
//! ## The write path
//!
//! ```text
//! source ──adapter──▶ NormalizedRun ──▶ records ──▶ artifact bytes ──▶ SEAL (durable)
//!                                                                   └──▶ WAL append (the ACK)
//!                                                                        └──▶ projection (rows/edges/posting/counts/time index)
//! ```
//!
//! The order is the contract:
//!
//! 1. the artifact **bytes** go into the lake's content-addressed chunk store and the lake is
//!    **sealed** — the bytes are on disk before anything is acknowledged;
//! 2. the **records** are appended to the event log — the append is fsync-before-reply, so a
//!    returned `Ok` means the record is durable, and the append is idempotent by event id, so
//!    re-absorbing the same source writes nothing;
//! 3. the **projection** (the row / edge / posting / count faces and the time-indexed timeline)
//!    is updated in memory and sealed with the next batch.
//!
//! A crash between 2 and 3 loses nothing: the event log is the source of truth and the
//! projection is rebuilt from it on the next open (see [`ExperimentRecordWriter::open`]).
//!
//! ## The faces
//!
//! - **row** — one row per record: `(kind, id)` → the chunk hash of the record's canonical JSON.
//! - **edge** — run → attempt, run → shard, owner → artifact, owner → metric.
//! - **posting** — the experiment fingerprint → the run that last carried it.
//! - **count** — the column face's fold accumulator: one `(metric, suite)` → `CountStat`.
//! - **time index** — the run's timeline, committed with an `IndexInput::time` zone map, so
//!   "which runs happened in this window" is a prune, not a scan.
//! - **vector** — not used, and deliberately: an experiment record carries measurements, not
//!   embeddings. Saying so is part of the schema.

use std::io;
use std::path::{Path, PathBuf};

use crate::event_log::{Appended, EventStore, NewEvent, MAX_BATCH};
use crate::experiment::schema::{event_id, Fingerprint, Record, RecordKind};
use crate::experiment::source::{adapter_for, NormalizedRun, SourceFormat};
use crate::{load_from_dir, seal_to_dir, IndexInput, Lorelake, SealReport};

/// The event-log table the record lives in.
pub const TABLE: &str = "experiments";

/// The ref the run timeline is committed under.
pub const TIMELINE_REF: &str = "experiments/timeline";

/// The sealed lake's directory name under the data directory.
pub const LAKE_DIR: &str = "lake";

/// What one absorb did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AbsorbReport {
    /// The format that was absorbed.
    pub format: String,
    /// How many runs the source held.
    pub runs: usize,
    /// How many records were written or found.
    pub records: usize,
    /// How many records were already there (the idempotent re-ingest).
    pub duplicates: usize,
    /// The run ids that were absorbed.
    pub run_ids: Vec<String>,
    /// The fingerprints the runs carry — the keys of "did we already run this?".
    pub fingerprints: Vec<String>,
}

/// A run the record already holds, as the query answers it.
#[derive(Clone, Debug, PartialEq)]
pub struct PriorRun {
    /// The run's id.
    pub run_id: String,
    /// Which format it was absorbed from.
    pub source_format: String,
    /// Where it came from.
    pub source_ref: String,
    /// When it started (unix seconds).
    pub started_at: Option<u64>,
    /// Its headline number.
    pub score: Option<f64>,
    /// The event-log revision it was written at.
    pub rev: u64,
    /// When it was written (unix milliseconds).
    pub ts_ms: u64,
}

/// The writer: the only way into the record.
pub struct ExperimentRecordWriter {
    lake: Lorelake,
    events: EventStore,
    data_dir: PathBuf,
}

impl ExperimentRecordWriter {
    /// Open the record at `data_dir`.
    ///
    /// The sealed lake is loaded from `<data_dir>/lake` and the event log is opened at
    /// `<data_dir>/events`. When the log holds records the projection does not (a crash between
    /// the acknowledgement and the projection), the projection is **rebuilt from the log** — the
    /// log is the source of truth, the projection is derived.
    ///
    /// # Errors
    /// Returns an error when the directory cannot be created or the log cannot be opened.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let lake_dir = data_dir.join(LAKE_DIR);
        let lake = load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &lake_dir)?
            .unwrap_or_else(Lorelake::with_ontology_defaults);
        let events = EventStore::open(data_dir)?;
        let mut writer = ExperimentRecordWriter {
            lake,
            events,
            data_dir: data_dir.to_path_buf(),
        };
        writer.rebuild_projection_if_behind()?;
        Ok(writer)
    }

    /// The lake the record projects into. Read-only: the writer is the only way to write it.
    #[must_use]
    pub fn lake(&self) -> &crate::Lorelake {
        &self.lake
    }

    /// The data directory the record lives in.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Absorb a source in `format` from `path`.
    ///
    /// # Errors
    /// Returns an error when the source cannot be read, is not in that format, or the record
    /// cannot be written durably.
    pub fn absorb(&mut self, format: SourceFormat, path: &Path) -> io::Result<AbsorbReport> {
        let adapter = adapter_for(format);
        let runs = adapter
            .absorb(path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut report = AbsorbReport {
            format: format.as_str().to_string(),
            ..AbsorbReport::default()
        };
        for run in runs {
            let written = self.record(run)?;
            report.runs += 1;
            report.records += written.records;
            report.duplicates += written.duplicates;
            report.run_ids.extend(written.run_ids);
            report.fingerprints.extend(written.fingerprints);
        }
        Ok(report)
    }

    /// Absorb a source in `format` from `path`, stamping every absorbed run with the code digest
    /// of `sources` when that list is not empty.
    ///
    /// This is what gives `experiment_record ingest --source` a producer: without it every
    /// adapter builds a five-field fingerprint, so `already-ran --source` can never match a
    /// stored run. An empty `sources` is exactly [`Self::absorb`] — the code identity stays
    /// [`UNKNOWN`](crate::experiment::schema::UNKNOWN) and the legacy key is kept.
    ///
    /// # Errors
    /// Returns an error when `sources` cannot be digested, when the source cannot be read, is not
    /// in that format, or when the record cannot be written durably.
    pub fn absorb_with_sources<P: AsRef<Path>>(
        &mut self,
        format: SourceFormat,
        path: &Path,
        sources: &[P],
    ) -> io::Result<AbsorbReport> {
        if sources.is_empty() {
            return self.absorb(format, path);
        }
        let digest = crate::experiment::source_digest::source_digest(sources)?;
        let adapter = adapter_for(format);
        let runs = adapter
            .absorb(path)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut report = AbsorbReport {
            format: format.as_str().to_string(),
            ..AbsorbReport::default()
        };
        for mut run in runs {
            stamp_source_digest(&mut run, &digest);
            let written = self.record(run)?;
            report.runs += 1;
            report.records += written.records;
            report.duplicates += written.duplicates;
            report.run_ids.extend(written.run_ids);
            report.fingerprints.extend(written.fingerprints);
        }
        Ok(report)
    }

    /// Write one normalised run and report what it did. The same durable path [`Self::absorb`] uses.
    ///
    /// # Errors
    /// Returns an error when the record cannot be written durably.
    pub fn record(&mut self, run: NormalizedRun) -> io::Result<AbsorbReport> {
        let format = run.run.source_format.clone();
        let written = self.write_run(run)?;
        Ok(AbsorbReport {
            format,
            runs: 1,
            records: written.records,
            duplicates: written.duplicates,
            run_ids: vec![written.run_id],
            fingerprints: vec![written.fingerprint],
        })
    }

    /// Append records to an existing stream without writing a run: a metric logged on a live run, a tag, a
    /// parameter, a run-info update, an artifact whose bytes are already in the lake.
    ///
    /// The order is the same contract as [`Self::write_run`]: the lake is sealed first, then the event log appends
    /// (fsync before reply, idempotent by event id), then the projection. Returns how many events were new.
    ///
    /// # Errors
    /// Returns an error when the lake or the log cannot be written.
    pub fn append_records(&mut self, stream: &str, records: &[Record]) -> io::Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        self.seal()?;
        let mut written = 0usize;
        for chunk in records.chunks(MAX_BATCH) {
            let events: Vec<NewEvent> = chunk
                .iter()
                .map(|record| NewEvent {
                    stream: stream.to_string(),
                    id: event_id(record),
                    data: record.to_json(),
                })
                .collect();
            let (appended, _head) = self.events.append(TABLE, events)?;
            for Appended { duplicate, .. } in appended {
                if !duplicate {
                    written += 1;
                }
            }
        }
        if written > 0 {
            self.apply_to_projection(records, "", &[])?;
        }
        Ok(written)
    }

    /// Put artifact bytes into the lake's content-addressed chunk store and return their address. The bytes are
    /// durable after the next [`Self::seal`] (which [`Self::append_records`] performs before it acknowledges).
    pub fn put_artifact_bytes(&mut self, bytes: &[u8]) -> String {
        self.lake.chunks.put_chunk(bytes)
    }

    /// Every record the log holds, in rev order, with the rev it was written at.
    ///
    /// # Errors
    /// Returns an error when the log cannot be read.
    pub fn records_with_rev(&self) -> io::Result<Vec<(u64, Record)>> {
        let (events, _head) = self.events.read(TABLE, 0, None, 1_000_000)?;
        Ok(events
            .into_iter()
            .filter_map(|e| Record::from_json(&e.data).map(|r| (e.rev, r)))
            .collect())
    }

    /// Write one normalised run: bytes first (sealed), then the record (the acknowledgement),
    /// then the projection.
    fn write_run(&mut self, run: NormalizedRun) -> io::Result<WrittenRun> {
        let run_id = run.run.run_id.clone();
        let fingerprint = run.run.fingerprint.clone();

        // 1. the artifact bytes, into the content-addressed chunk store.
        let mut artifacts = Vec::new();
        let mut ids: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        for source in &run.artifacts {
            let owner = source.owner.clone().unwrap_or_else(|| run_id.clone());
            let base = format!("{owner}/{}", source.role);
            let mut record = crate::experiment::schema::ArtifactRecord::new(
                &owner,
                &source.role,
                source.bytes.len() as u64,
                source.digest.clone(),
            );
            // Two artifacts can share a role (every trial has an `events.jsonl`), so the id is
            // made unique here rather than silently losing one of them.
            let n = ids.entry(base.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                record.artifact_id = format!("{base}#{n}");
            }
            record.media_type = source.media_type.clone();
            record.integrity = source.integrity.clone();
            record.source_path = source.source_path.clone();
            record.chunk_hash = Some(self.lake.chunks.put_chunk(&source.bytes));
            artifacts.push(record);
        }

        // 2. the records.
        let mut metrics: Vec<crate::experiment::schema::MetricRecord> = Vec::new();
        let mut metric_ids: std::collections::BTreeMap<String, u32> =
            std::collections::BTreeMap::new();
        for metric in &run.metrics {
            let mut metric = metric.clone();
            let n = metric_ids.entry(metric.metric_id.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                metric.metric_id = format!("{}#{}", metric.metric_id, n);
            }
            metrics.push(metric);
        }
        let mut records: Vec<Record> = Vec::new();
        records.push(Record::Run(run.run.clone()));
        for attempt in &run.attempts {
            records.push(Record::Attempt(attempt.clone()));
        }
        for shard in &run.shards {
            records.push(Record::Shard(shard.clone()));
        }
        for artifact in &artifacts {
            records.push(Record::Artifact(artifact.clone()));
        }
        for metric in &metrics {
            records.push(Record::Metric(metric.clone()));
        }
        for annotation in &run.annotations {
            records.push(Record::Annotation(annotation.clone()));
        }

        // 3. the bytes are durable before anything is acknowledged.
        self.seal()?;

        // 4. the acknowledgement: the event log's append is fsync-before-reply and idempotent.
        let mut duplicates = 0usize;
        let mut written = 0usize;
        for chunk in records.chunks(MAX_BATCH) {
            let events: Vec<NewEvent> = chunk
                .iter()
                .map(|record| NewEvent {
                    stream: fingerprint.clone(),
                    id: event_id(record),
                    data: record.to_json(),
                })
                .collect();
            let (appended, _head) = self.events.append(TABLE, events)?;
            for Appended { duplicate, .. } in appended {
                if duplicate {
                    duplicates += 1;
                } else {
                    written += 1;
                }
            }
        }

        // 5. the projection: the row, edge, posting and count faces, and the time index.
        // A re-absorb that wrote nothing new changes nothing in the projection either — the
        // time index must not grow a second copy of the same timeline.
        if written > 0 {
            self.apply_to_projection(&records, &run.run.run_id, &run.timeline)?;
        }

        Ok(WrittenRun {
            run_id,
            fingerprint,
            records: written + duplicates,
            duplicates,
        })
    }

    /// Put the records into the lake's faces and commit the run's timeline.
    fn apply_to_projection(
        &mut self,
        records: &[Record],
        run_id: &str,
        timeline: &[u64],
    ) -> io::Result<()> {
        for record in records {
            let hash = self.lake.chunks.put_chunk(&record.to_json());
            self.lake.rows.put(
                (
                    record.kind().row_kind().to_string(),
                    record.id().to_string(),
                ),
                hash,
            );
            match record {
                Record::Attempt(a) => {
                    self.lake.edges.put(
                        (a.run_id.clone(), a.attempt_id.clone()),
                        relationship(&a.run_id, &a.attempt_id, "has_attempt"),
                    );
                    if let Some(shard) = &a.shard_id {
                        self.lake.edges.put(
                            (shard.clone(), a.attempt_id.clone()),
                            relationship(shard, &a.attempt_id, "has_attempt"),
                        );
                    }
                }
                Record::Shard(s) => {
                    self.lake.edges.put(
                        (s.run_id.clone(), s.shard_id.clone()),
                        relationship(&s.run_id, &s.shard_id, "has_shard"),
                    );
                }
                Record::Artifact(a) => {
                    self.lake.edges.put(
                        (a.owner_id.clone(), a.artifact_id.clone()),
                        relationship(&a.owner_id, &a.artifact_id, "has_artifact"),
                    );
                }
                Record::Metric(m) => {
                    self.lake.edges.put(
                        (m.owner_id.clone(), m.metric_id.clone()),
                        relationship(&m.owner_id, &m.metric_id, "has_metric"),
                    );
                }
                Record::Annotation(a) => {
                    self.lake.edges.put(
                        (a.owner_id.clone(), a.annotation_id.clone()),
                        relationship(&a.owner_id, &a.annotation_id, "has_annotation"),
                    );
                }
                Record::Run(r) => {
                    self.lake
                        .posting
                        .put(format!("fingerprint:{}", r.fingerprint), r.run_id.clone());
                    self.lake
                        .posting
                        .put(format!("run:{}", r.run_id), r.run_id.clone());
                }
            }
        }
        // The column face: one fold accumulator per (metric, suite).
        for record in records {
            let Record::Metric(m) = record else { continue };
            let suite = self.suite_of(&m.owner_id);
            let key = (format!("metric:{}", m.name), suite);
            let mut stat = self.lake.counts.get(&key).copied().unwrap_or_default();
            stat.sum += m.value;
            stat.sum_sq += m.value * m.value;
            stat.n += 1;
            self.lake.counts.put(key, stat);
        }
        // The time index: the run's timeline, with its zone map.
        if !timeline.is_empty() {
            self.commit_timeline(run_id, timeline)?;
        }
        Ok(())
    }

    /// Commit the run's timeline as a time-indexed segment of the timeline ref.
    fn commit_timeline(&mut self, run_id: &str, timeline: &[u64]) -> io::Result<()> {
        let stamps: Vec<String> = timeline.iter().map(u64::to_string).collect();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(run_id.as_bytes());
        bytes.push(b'\t');
        bytes.extend_from_slice(stamps.join(",").as_bytes());
        let segment = IndexInput::time(&bytes, timeline);
        let version = match self.lake.resolve_ref(TIMELINE_REF) {
            Some(_) => self.lake.append_indexed(TIMELINE_REF, &bytes, &[segment]),
            None => Some(self.lake.commit_indexed(TIMELINE_REF, &bytes, &[segment])),
        };
        if version.is_none() {
            return Err(io::Error::other("the timeline commit produced no version"));
        }
        Ok(())
    }

    /// The suite a record's owner belongs to, read back from the row face.
    fn suite_of(&self, owner_id: &str) -> String {
        let run_id = owner_id.split(['#', '@']).next().unwrap_or(owner_id);
        let Some(hash) = self
            .lake
            .rows
            .get(&("experiment.run".to_string(), run_id.to_string()))
        else {
            return "unknown".to_string();
        };
        let mut buf = Vec::new();
        if !self.lake.chunks.read_chunk_into(hash, &mut buf) {
            return "unknown".to_string();
        }
        serde_json::from_slice::<serde_json::Value>(&buf)
            .ok()
            .and_then(|v| v.get("suite").and_then(|s| s.as_str()).map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// The query: **did we already run this?**
    ///
    /// The fingerprint is the key and it carries no source-format field, so the answer spans
    /// every format the record holds.
    ///
    /// # Errors
    /// Returns an error when the log cannot be read.
    pub fn already_ran(&self, fingerprint: &Fingerprint) -> io::Result<Vec<PriorRun>> {
        let key = fingerprint.key();
        let (events, _head) = self.events.read(TABLE, 0, Some(&key), 100_000)?;
        let mut out = Vec::new();
        for event in events {
            let Some(Record::Run(run)) = Record::from_json(&event.data) else {
                continue;
            };
            out.push(PriorRun {
                run_id: run.run_id,
                source_format: run.source_format,
                source_ref: run.source_ref,
                started_at: run.started_at,
                score: run.score,
                rev: event.rev,
                ts_ms: event.ts_ms,
            });
        }
        Ok(out)
    }

    /// Every run the record holds.
    ///
    /// # Errors
    /// Returns an error when the log cannot be read.
    pub fn all_runs(&self) -> io::Result<Vec<PriorRun>> {
        let (events, _head) = self.events.read(TABLE, 0, None, 1_000_000)?;
        let mut out = Vec::new();
        for event in events {
            let Some(Record::Run(run)) = Record::from_json(&event.data) else {
                continue;
            };
            out.push(PriorRun {
                run_id: run.run_id,
                source_format: run.source_format,
                source_ref: run.source_ref,
                started_at: run.started_at,
                score: run.score,
                rev: event.rev,
                ts_ms: event.ts_ms,
            });
        }
        Ok(out)
    }

    /// The runs whose timeline falls in `[from, to]` (unix seconds) — answered by pruning the
    /// time index's zone maps, not by scanning the records.
    ///
    /// # Errors
    /// Returns an error when the timeline cannot be read.
    pub fn runs_in_window(&self, from: u64, to: u64) -> io::Result<Vec<String>> {
        let Some(version) = self.lake.resolve_ref(TIMELINE_REF) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for at in self.lake.time_segments(&version, from, to) {
            // The durable read: a segment whose chunk is backed on disk (a lake reloaded from
            // disk) is read from its file, not from RAM.
            let Some(segment) = self.lake.read_segment_bytes(&version, at) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&segment) else {
                continue;
            };
            // The segment's bytes are the run id, a tab, then the timestamps.
            if let Some((run_id, _)) = text.split_once('\t') {
                out.push(run_id.to_string());
            }
        }
        Ok(out)
    }

    /// How many records the log holds.
    ///
    /// # Errors
    /// Returns an error when the log cannot be read.
    pub fn count_records(&self) -> io::Result<usize> {
        let (events, _head) = self.events.read(TABLE, 0, None, 1_000_000)?;
        Ok(events.len())
    }

    /// Seal the projection to disk.
    ///
    /// # Errors
    /// Returns an error when the lake cannot be written.
    pub fn seal(&mut self) -> io::Result<SealReport> {
        seal_to_dir(&self.lake, &self.data_dir.join(LAKE_DIR))
    }

    /// The time index's current version, when there is one.
    #[must_use]
    pub fn timeline_version(&self) -> Option<String> {
        self.lake.resolve_ref(TIMELINE_REF)
    }

    /// How many rows the projection holds.
    #[must_use]
    pub fn projection_rows(&self) -> usize {
        self.lake.rows.len()
    }

    /// The lake's row face: `(kind, id)` → the record's JSON.
    #[must_use]
    pub fn row(&self, kind: RecordKind, id: &str) -> Option<String> {
        let hash = self
            .lake
            .rows
            .get(&(kind.row_kind().to_string(), id.to_string()))?;
        let mut buf = Vec::new();
        if !self.lake.chunks.read_chunk_into(hash, &mut buf) {
            return None;
        }
        String::from_utf8(buf).ok()
    }

    /// The lake's count face: the fold accumulator for `(metric, suite)`.
    #[must_use]
    pub fn metric_stat(&self, metric: &str, suite: &str) -> Option<(f64, f64, i64)> {
        let stat = self
            .lake
            .counts
            .get(&(format!("metric:{metric}"), suite.to_string()))?;
        Some((stat.sum, stat.sum_sq, stat.n))
    }

    /// The artifact's bytes, by the content address the record stored.
    #[must_use]
    pub fn artifact_bytes(&self, chunk_hash: &str) -> Option<Vec<u8>> {
        let mut buf = Vec::new();
        if !self.lake.chunks.read_chunk_into(chunk_hash, &mut buf) {
            return None;
        }
        Some(buf)
    }

    /// Rebuild the projection when the log is ahead of it (a crash between the acknowledgement
    /// and the projection). The log is the source of truth; the projection is derived.
    fn rebuild_projection_if_behind(&mut self) -> io::Result<()> {
        let head = self.events.head(TABLE).unwrap_or(0);
        if self.lake.rows.len() >= head as usize {
            return Ok(());
        }
        let (events, _head) = self.events.read(TABLE, 0, None, 1_000_000)?;
        let mut timeline: Vec<u64> = Vec::new();
        let mut run_id = String::new();
        for event in events {
            let Some(record) = Record::from_json(&event.data) else {
                continue;
            };
            if let Record::Run(run) = &record {
                run_id = run.run_id.clone();
                if let Some(ts) = run.started_at {
                    timeline.push(ts);
                }
            }
            self.apply_to_projection(std::slice::from_ref(&record), &run_id, &[])?;
        }
        if !timeline.is_empty() {
            self.commit_timeline(&run_id, &timeline)?;
        }
        Ok(())
    }
}

/// What one run's write did.
struct WrittenRun {
    run_id: String,
    fingerprint: String,
    records: usize,
    duplicates: usize,
}

/// An edge between two records.
fn relationship(from: &str, to: &str, kind: &str) -> crate::ontology::Relationship {
    crate::ontology::Relationship::new(format!("{from}->{to}"), from, to, kind, Vec::new())
}

/// Re-key a normalised run onto a known code digest.
///
/// The run's own columns are kept exactly as the adapter produced them; only the code identity
/// changes, so the stored key (`RunRecord::fingerprint`, which the posting index is keyed by) and
/// the record's `source_digest` column agree with what
/// [`Fingerprint::key`] computes for the six-field tuple.
fn stamp_source_digest(run: &mut NormalizedRun, digest: &str) {
    let fingerprint = Fingerprint::new(
        &run.run.suite,
        &run.run.target,
        &run.run.model,
        &run.run.config_digest,
        &run.run.dataset_digest,
    )
    .with_source_digest(digest);
    run.run.source_digest = fingerprint.source_digest.clone();
    run.run.fingerprint = fingerprint.key();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("exp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn an_empty_record_answers_nothing() {
        let dir = scratch("empty");
        let w = ExperimentRecordWriter::open(&dir).unwrap();
        assert!(w
            .already_ran(&Fingerprint::new("s", "t", "m", "c", "d"))
            .unwrap()
            .is_empty());
        assert_eq!(w.count_records().unwrap(), 0);
    }

    #[test]
    fn a_sealed_record_reopens_with_its_records() {
        let dir = scratch("reopen");
        {
            let mut w = ExperimentRecordWriter::open(&dir).unwrap();
            w.seal().unwrap();
        }
        let w = ExperimentRecordWriter::open(&dir).unwrap();
        assert_eq!(
            w.count_records().unwrap(),
            0,
            "an empty record reopens empty"
        );
    }
}

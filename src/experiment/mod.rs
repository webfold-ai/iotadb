//! `iotadb::experiment` — the **experiment record**: the one place a run of anything is recorded.
//!
//! Six formats (peregrine-agent's intent artifacts, caretaker-evidence's signed event stream,
//! agent-evals' `MetricsReport`, the experiment binaries' stdout, MLflow's file store, and ATIF
//! v2.0 / Harbor trajectories and event streams) are
//! absorbed into **one schema** with five measurement kinds — run, attempt, shard, artifact,
//! metric — plus the annotation kind a tracking client's params, tags and run-info updates use, and
//! written through **one writer** into iotadb's own faces. There is no second store: the
//! event log is the write-ahead log (fsync before the acknowledgement, idempotent by event id)
//! and the lake is the content-addressed, time-indexed projection of it.
//!
//! [`mlflow`] also serves MLflow's tracking API over the same records.
//!
//! ## The key
//!
//! [`schema::Fingerprint`] is `(suite, target, model, config_digest, dataset_digest, source_digest)`. It carries
//! **no source-format field**, so the same experiment recorded by two different tools produces
//! the same key — which is what makes the query "did we already run this?" answer across every
//! format the record holds rather than within one format. `source_digest` is a code digest, not a
//! format: [`source_digest::source_digest`] hashes the crate paths a run built from, so the same
//! experiment on different code is a different key (and an unknown code identity only matches
//! another unknown one).
//!
//! ## The shape of it
//!
//! ```text
//! run      one invocation of a benchmark or experiment
//! attempt  one repetition or trial inside a run
//! shard    one separately-reportable slice of a run's work
//! artifact one file or blob the run produced or consumed
//! metric   one measured number
//! ```
//!
//! ## What replaced what
//!
//! This module used to be a RAM-only `ExperimentStore` — four `wirefold::Table`s in a struct, no
//! persistence, never wired to anything. A record that forgets on restart is the failure the
//! durable faces exist to prevent, so it was **deleted, not wrapped**: the durable record below
//! is the only experiment store in iotadb.
//!
//! See `docs/EXPERIMENT-RECORD.md` for the schema, the migration note per source format, and
//! the control ids this is bound to.

pub mod adapters;
pub mod mlflow;
pub mod schema;
pub mod source;
pub mod source_digest;
pub mod writer;

#[cfg(test)]
mod tests;

/// The earlier in-memory experiment store (runs, attempts, artifact refs). The durable record schema below replaces it for
/// anything that must survive a restart; the review layer still reads its `ArtifactRef`.
pub mod store;
pub use store::ArtifactRef;

/// A run report: the metrics table and the query that produced it, as an artifact record.
pub mod report;
pub use report::{MetricRow, RunReport, REPORT_MEDIA_TYPE, REPORT_ROLE, REPORT_SCHEMA};

pub use schema::{
    AnnotationRecord, ArtifactRecord, AttemptRecord, Fingerprint, Identity, MetricRecord, Record,
    RecordKind, RunRecord, ShardRecord, SCHEMA_VERSION, UNKNOWN,
};
pub use source::{
    adapter_for, AdapterError, NormalizedRun, SourceAdapter, SourceArtifact, SourceFormat,
};
pub use writer::{AbsorbReport, ExperimentRecordWriter, PriorRun, LAKE_DIR, TABLE, TIMELINE_REF};

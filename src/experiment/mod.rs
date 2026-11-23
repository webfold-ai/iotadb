//! `iotadb::experiment` — the **experiment record**: the one place a run of anything is recorded.
//!
//! Four historical formats (peregrine-agent's intent artifacts, caretaker-evidence's signed
//! event stream, agent-evals' `MetricsReport`, and the webfold-experiments binaries' stdout) are
//! absorbed into **one schema** with five record kinds — run, attempt, shard, artifact, metric —
//! and written through **one writer** into iotadb's own faces. There is no second store: the
//! event log is the write-ahead log (fsync before the acknowledgement, idempotent by event id)
//! and the lake is the content-addressed, time-indexed projection of it.
//!
//! ## The key
//!
//! [`schema::Fingerprint`] is `(suite, target, model, config_digest, dataset_digest)`. It carries
//! **no source-format field**, so the same experiment recorded by two different tools produces
//! the same key — which is what makes the query "did we already run this?" answer across every
//! format the record holds rather than within one format.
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
pub mod schema;
pub mod source;
pub mod writer;

#[cfg(test)]
mod tests;

/// The earlier in-memory experiment store (runs, attempts, artifact refs). The durable record schema below replaces it for
/// anything that must survive a restart; the review layer still reads its `ArtifactRef`.
pub mod store;
pub use store::ArtifactRef;

pub use schema::{
    ArtifactRecord, AttemptRecord, Fingerprint, Identity, MetricRecord, Record, RecordKind, RunRecord, ShardRecord,
    SCHEMA_VERSION, UNKNOWN,
};
pub use source::{AdapterError, NormalizedRun, SourceAdapter, SourceArtifact, SourceFormat, adapter_for};
pub use writer::{AbsorbReport, ExperimentRecordWriter, PriorRun, LAKE_DIR, TABLE, TIMELINE_REF};

//! The source side of the record: six formats, one normalised shape.
//!
//! Each source format gets one adapter. An adapter's only job is to turn a directory or file in
//! that format into [`NormalizedRun`]s — the format-independent shape the writer stores. Nothing
//! downstream knows which format a record came from except the `source_format` column, and that
//! column is deliberately **not** part of the fingerprint.

use std::fmt;
use std::path::Path;

use crate::experiment::schema::{
    sha256_hex, AnnotationRecord, AttemptRecord, MetricRecord, RunRecord, ShardRecord,
};

/// The six formats the record absorbs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFormat {
    /// peregrine-agent `crates/intent/artifacts/` — the richest: per-trial event logs with a
    /// tamper-evident digest chain, transcripts, patches, results, stats.
    PeregrineAgent,
    /// caretaker-evidence — the ED25519-signed evidence event stream.
    CaretakerEvidence,
    /// agent-evals — one `MetricsReport` per benchmark run.
    AgentEvals,
    /// The experiment binaries — the captured stdout of one of them.
    ExperimentsBin,
    /// MLflow's file store (`mlruns/<experiment_id>/<run_id>/`): `meta.yaml`, `params/`, `metrics/`,
    /// `tags/`, `artifacts/`.
    Mlflow,
    /// ATIF v2.0 trajectories (`.atif.jsonl`), streaming events (`.atif-e.jsonl`), and Harbor
    /// trial/job directories (including v1.x `trajectory.json`).
    AtifV2,
}

impl SourceFormat {
    /// The format's stable name — the `source_format` column.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SourceFormat::PeregrineAgent => "peregrine-agent",
            SourceFormat::CaretakerEvidence => "caretaker-evidence",
            SourceFormat::AgentEvals => "agent-evals",
            SourceFormat::ExperimentsBin => "experiments-bin",
            SourceFormat::Mlflow => "mlflow",
            SourceFormat::AtifV2 => "atif-v2",
        }
    }

    /// Every format, in the order the migration notes list them.
    #[must_use]
    pub fn all() -> [SourceFormat; 6] {
        [
            SourceFormat::PeregrineAgent,
            SourceFormat::CaretakerEvidence,
            SourceFormat::AgentEvals,
            SourceFormat::ExperimentsBin,
            SourceFormat::Mlflow,
            SourceFormat::AtifV2,
        ]
    }

    /// Parse a format name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::all().into_iter().find(|f| f.as_str() == s)
    }
}

impl fmt::Display for SourceFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One artifact a run produced or consumed, with its bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceArtifact {
    /// What the artifact is ("events", "transcript", "patch", "result", "stdout", ...).
    pub role: String,
    /// The record the artifact belongs to — the attempt for a trial's own files, the run for the
    /// rest. The writer falls back to the run.
    pub owner: Option<String>,
    /// The artifact's media type.
    pub media_type: String,
    /// The artifact's bytes.
    pub bytes: Vec<u8>,
    /// sha256 of the bytes.
    pub digest: String,
    /// The tamper-evident value the source published for it, when it published one.
    pub integrity: Option<String>,
    /// Where the artifact came from.
    pub source_path: Option<String>,
}

impl SourceArtifact {
    /// An artifact from bytes.
    #[must_use]
    pub fn new(role: &str, media_type: &str, bytes: Vec<u8>) -> Self {
        let digest = sha256_hex(&bytes);
        SourceArtifact {
            role: role.to_string(),
            owner: None,
            media_type: media_type.to_string(),
            bytes,
            digest,
            integrity: None,
            source_path: None,
        }
    }

    /// Attach the record the artifact belongs to.
    #[must_use]
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// Attach the source's tamper-evident value.
    #[must_use]
    pub fn with_integrity(mut self, integrity: impl Into<String>) -> Self {
        self.integrity = Some(integrity.into());
        self
    }

    /// Attach the path the artifact came from.
    #[must_use]
    pub fn with_source_path(mut self, path: impl Into<String>) -> Self {
        self.source_path = Some(path.into());
        self
    }
}

/// A run, normalised out of whatever format it arrived in.
#[derive(Clone, Debug, PartialEq)]
pub struct NormalizedRun {
    /// The run itself.
    pub run: RunRecord,
    /// The run's attempts.
    pub attempts: Vec<AttemptRecord>,
    /// The run's shards.
    pub shards: Vec<ShardRecord>,
    /// The run's artifacts, with their bytes.
    pub artifacts: Vec<SourceArtifact>,
    /// The run's metrics.
    pub metrics: Vec<MetricRecord>,
    /// The run's and attempts' key/value annotations (extensions, tags, parameters, stop reasons).
    pub annotations: Vec<AnnotationRecord>,
    /// The run's timeline (unix seconds) — the zone map of the time index segment.
    pub timeline: Vec<u64>,
}

/// Why an adapter could not read a source.
#[derive(Debug)]
pub enum AdapterError {
    /// The source could not be read.
    Io(std::io::Error),
    /// The source was read but is not in the format the adapter expects.
    Shape(String),
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdapterError::Io(e) => write!(f, "io: {e}"),
            AdapterError::Shape(m) => write!(f, "shape: {m}"),
        }
    }
}

impl std::error::Error for AdapterError {}

impl From<std::io::Error> for AdapterError {
    fn from(e: std::io::Error) -> Self {
        AdapterError::Io(e)
    }
}

/// One source format's reader.
pub trait SourceAdapter {
    /// The format this adapter reads.
    fn format(&self) -> SourceFormat;

    /// Read every run in `path` (a file or a directory, depending on the format).
    ///
    /// # Errors
    /// Returns [`AdapterError`] when the source cannot be read or is not in this format.
    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError>;
}

/// The adapter for a format.
#[must_use]
pub fn adapter_for(format: SourceFormat) -> Box<dyn SourceAdapter> {
    match format {
        SourceFormat::PeregrineAgent => {
            Box::new(crate::experiment::adapters::peregrine::PeregrineAdapter)
        }
        SourceFormat::CaretakerEvidence => {
            Box::new(crate::experiment::adapters::caretaker::CaretakerAdapter)
        }
        SourceFormat::AgentEvals => {
            Box::new(crate::experiment::adapters::agent_evals::AgentEvalsAdapter)
        }
        SourceFormat::ExperimentsBin => {
            Box::new(crate::experiment::adapters::experiments_bin::ExperimentsBinAdapter)
        }
        SourceFormat::Mlflow => Box::new(crate::experiment::adapters::mlflow::MlflowAdapter),
        SourceFormat::AtifV2 => Box::new(crate::experiment::adapters::atif::AtifV2Adapter),
    }
}

/// Read a JSON file into a `serde_json::Value`.
pub(crate) fn read_json(path: &Path) -> Result<serde_json::Value, AdapterError> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| AdapterError::Shape(format!("{}: {e}", path.display())))
}

/// Parse a `serde_json::Value` as a string, when it is one.
pub(crate) fn as_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_string)
}

/// Parse a `serde_json::Value` as a u64, when it is one.
pub(crate) fn as_u64(v: &serde_json::Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64())
}

/// Parse a `serde_json::Value` as an f64, when it is one.
pub(crate) fn as_f64(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64())
}

/// Parse a `serde_json::Value` as a bool, when it is one.
pub(crate) fn as_bool(v: &serde_json::Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

/// The first present string among `keys`.
pub(crate) fn first_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| as_str(v, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_six_formats_have_stable_names() {
        let names: Vec<&str> = SourceFormat::all().iter().map(|f| f.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "peregrine-agent",
                "caretaker-evidence",
                "agent-evals",
                "experiments-bin",
                "mlflow",
                "atif-v2",
            ]
        );
        assert_eq!(
            SourceFormat::parse("agent-evals"),
            Some(SourceFormat::AgentEvals)
        );
        assert_eq!(SourceFormat::parse("mlflow"), Some(SourceFormat::Mlflow));
        assert_eq!(SourceFormat::parse("atif-v2"), Some(SourceFormat::AtifV2));
        assert_eq!(SourceFormat::parse("nope"), None);
    }

    #[test]
    fn an_artifact_carries_its_own_digest_and_may_carry_an_integrity_value() {
        let a = SourceArtifact::new("events", "application/x-ndjson", b"{}\n".to_vec())
            .with_integrity("deadbeef");
        assert_eq!(a.digest, sha256_hex(b"{}\n"));
        assert_eq!(a.integrity.as_deref(), Some("deadbeef"));
    }
}

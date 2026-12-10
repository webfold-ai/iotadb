//! The experiment record's schema: five record kinds over one fingerprint.
//!
//! One schema, five kinds, one key. The key is the [`Fingerprint`]: the tuple that says *what
//! experiment was run* — `(suite, target, model, config_digest, dataset_digest)` — and it is
//! deliberately **format-blind**: it carries no source-format field, so the same experiment
//! recorded by two different tools produces the same fingerprint and therefore the same answer to
//! "did we already run this?".
//!
//! The five kinds:
//!
//! | kind | one row is | grain |
//! |---|---|---|
//! | [`RunRecord`] | one invocation of a benchmark or experiment | the run |
//! | [`AttemptRecord`] | one repetition / trial inside a run | the attempt |
//! | [`ShardRecord`] | one separately-reportable slice of a run's work | the shard |
//! | [`ArtifactRecord`] | one file or blob the run produced or consumed | the artifact |
//! | [`MetricRecord`] | one measured number | the metric |
//!
//! Every record carries the [`SCHEMA_VERSION`] it was written under, and every id is derived
//! from the source's own identity, so re-absorbing the same source is a no-op rather than a
//! second copy (see [`crate::experiment::writer`]).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The schema version every record carries.
pub const SCHEMA_VERSION: &str = "iotadb.experiment/1";

/// The sentinel for a field a source format cannot supply.
///
/// Fail-closed: a fingerprint with an `unknown` field only matches another fingerprint with
/// `unknown` in the *same* position, so a missing field can never turn into a false "yes, we
/// already ran this".
pub const UNKNOWN: &str = "unknown";

/// sha256 of `bytes`, lowercase hex — the same digest the sources use for their own artifacts.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The five record kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordKind {
    /// One invocation of a benchmark or experiment.
    Run,
    /// One repetition or trial inside a run.
    Attempt,
    /// One separately-reportable slice of a run's work.
    Shard,
    /// One file or blob the run produced or consumed.
    Artifact,
    /// One measured number.
    Metric,
    /// One key/value annotation on a run or attempt: a parameter, a tag, or a run-info update.
    Annotation,
}

impl RecordKind {
    /// The kind's stable name — the row face's `kind` half.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RecordKind::Run => "run",
            RecordKind::Attempt => "attempt",
            RecordKind::Shard => "shard",
            RecordKind::Artifact => "artifact",
            RecordKind::Metric => "metric",
            RecordKind::Annotation => "annotation",
        }
    }

    /// The row face's `kind` half: namespaced, so an experiment row never collides with an
    /// ontology row of the same bare name.
    #[must_use]
    pub fn row_kind(self) -> &'static str {
        match self {
            RecordKind::Run => "experiment.run",
            RecordKind::Attempt => "experiment.attempt",
            RecordKind::Shard => "experiment.shard",
            RecordKind::Artifact => "experiment.artifact",
            RecordKind::Metric => "experiment.metric",
            RecordKind::Annotation => "experiment.annotation",
        }
    }

    /// Every kind, in write order (parents before children).
    #[must_use]
    pub fn all() -> [RecordKind; 6] {
        [
            RecordKind::Run,
            RecordKind::Attempt,
            RecordKind::Shard,
            RecordKind::Artifact,
            RecordKind::Metric,
            RecordKind::Annotation,
        ]
    }
}

/// What experiment was run — the key the whole record hangs off.
///
/// Format-blind on purpose: there is no source-format field, so a peregrine-agent run and an
/// agent-evals run of the same experiment share a fingerprint and therefore share an answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// The suite: the benchmark family or task suite ("domains/tiny", "reasoning", ...).
    pub suite: String,
    /// The target: what was measured ("mmlu", "base", "omnidoc_ocr", ...).
    pub target: String,
    /// The model under test (the runner, when the harness is the thing under test).
    pub model: String,
    /// The digest of the configuration that produced the run (binary + instrument, ...).
    pub config_digest: String,
    /// The digest of the dataset the run measured.
    pub dataset_digest: String,
}

impl Fingerprint {
    /// A fingerprint with every field set, empty strings normalised to [`UNKNOWN`].
    #[must_use]
    pub fn new(
        suite: impl AsRef<str>,
        target: impl AsRef<str>,
        model: impl AsRef<str>,
        config_digest: impl AsRef<str>,
        dataset_digest: impl AsRef<str>,
    ) -> Self {
        let norm = |s: &str| if s.trim().is_empty() { UNKNOWN.to_string() } else { s.trim().to_string() };
        Fingerprint {
            suite: norm(suite.as_ref()),
            target: norm(target.as_ref()),
            model: norm(model.as_ref()),
            config_digest: norm(config_digest.as_ref()),
            dataset_digest: norm(dataset_digest.as_ref()),
        }
    }

    /// The fingerprint's key: sha256 over the five fields, NUL-separated.
    ///
    /// NUL-separated so no field value can forge a different tuple by containing the separator.
    #[must_use]
    pub fn key(&self) -> String {
        let mut buf = Vec::new();
        for field in [&self.suite, &self.target, &self.model, &self.config_digest, &self.dataset_digest] {
            buf.extend_from_slice(field.as_bytes());
            buf.push(0);
        }
        sha256_hex(&buf)
    }
}

/// The provenance of the thing that produced a run: the binary, the instrument, the source tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// sha256 of the binary under test.
    pub binary_sha256: Option<String>,
    /// sha256 of the instrument (the harness / scorer).
    pub instrument_sha256: Option<String>,
    /// sha256 of the source tree the tasks came from.
    pub source_sha256: Option<String>,
    /// The git commit the run was made from.
    pub git_head: Option<String>,
    /// The host the run happened on.
    pub host: Option<String>,
    /// The mode the run was made in ("scripted", "live", ...).
    pub mode: Option<String>,
}

/// One invocation of a benchmark or experiment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// The schema version.
    pub schema: String,
    /// Globally unique id: `<source_format>:<source run id>`.
    pub run_id: String,
    /// The fingerprint's key.
    pub fingerprint: String,
    /// The suite.
    pub suite: String,
    /// The target.
    pub target: String,
    /// The model under test.
    pub model: String,
    /// The configuration digest.
    pub config_digest: String,
    /// The dataset digest.
    pub dataset_digest: String,
    /// Which format this record was absorbed from ("peregrine-agent", "caretaker-evidence", ...).
    pub source_format: String,
    /// Where the record came from (a path, a URL, a stream name).
    pub source_ref: String,
    /// When the run started (unix seconds).
    pub started_at: Option<u64>,
    /// When the run finished (unix seconds).
    pub finished_at: Option<u64>,
    /// "completed" | "failed" | "partial" | ... — the source's own verdict, lower-cased.
    pub status: String,
    /// The headline number (accuracy, score, mean reward, ...).
    pub score: Option<f64>,
    /// The unit of [`RunRecord::score`].
    pub score_units: Option<String>,
    /// How many attempts the run made.
    pub n_attempts: u32,
    /// The repetition count the run asked for (k).
    pub k: Option<u32>,
    /// The data split ("train", "held-out", ...).
    pub split: Option<String>,
    /// The stratum, when the run was bucketed.
    pub strata: Option<String>,
    /// The provenance of the thing that produced the run.
    pub identity: Identity,
}

impl RunRecord {
    /// A run record with the schema stamped in.
    #[must_use]
    pub fn new(run_id: String, fingerprint: &Fingerprint, source_format: &str, source_ref: &str) -> Self {
        RunRecord {
            schema: SCHEMA_VERSION.to_string(),
            run_id,
            fingerprint: fingerprint.key(),
            suite: fingerprint.suite.clone(),
            target: fingerprint.target.clone(),
            model: fingerprint.model.clone(),
            config_digest: fingerprint.config_digest.clone(),
            dataset_digest: fingerprint.dataset_digest.clone(),
            source_format: source_format.to_string(),
            source_ref: source_ref.to_string(),
            started_at: None,
            finished_at: None,
            status: "unknown".to_string(),
            score: None,
            score_units: None,
            n_attempts: 0,
            k: None,
            split: None,
            strata: None,
            identity: Identity::default(),
        }
    }
}

/// One repetition or trial inside a run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// The schema version.
    pub schema: String,
    /// `<run_id>#<index>`.
    pub attempt_id: String,
    /// The run this attempt belongs to.
    pub run_id: String,
    /// The shard this attempt belongs to, when the run has shards.
    pub shard_id: Option<String>,
    /// The attempt's index inside the run.
    pub index: u32,
    /// The task or case the attempt measured.
    pub task: String,
    /// How the attempt ended ("completed", "agent_error", "ceiling", "infra", ...).
    pub terminal: String,
    /// The attempt's reward or score.
    pub reward: Option<f64>,
    /// How long the attempt took (milliseconds).
    pub wall_ms: Option<u64>,
    /// Whether the attempt was graded at all.
    pub graded: bool,
    /// The grading status ("observed", "ungraded", ...).
    pub grading_status: Option<String>,
    /// The model the attempt used.
    pub model: Option<String>,
    /// sha256 of the binary under test.
    pub binary_sha256: Option<String>,
    /// sha256 of the instrument.
    pub instrument_sha256: Option<String>,
    /// sha256 of the source tree.
    pub source_sha256: Option<String>,
    /// sha256 of the patch the attempt produced.
    pub patch_sha256: Option<String>,
    /// The tamper-evident digest head the source published for its event log.
    pub chain_head: Option<String>,
    /// Whether the source's digest chain was **verified** against the event log's bytes.
    pub chain_verified: Option<bool>,
    /// How many events the chain covered.
    pub chain_count: Option<u64>,
    /// How many events the attempt emitted.
    pub events: Option<u64>,
    /// When the attempt started (unix seconds).
    pub started_at: Option<u64>,
    /// When the attempt finished (unix seconds).
    pub finished_at: Option<u64>,
}

impl AttemptRecord {
    /// An attempt record with the schema stamped in.
    #[must_use]
    pub fn new(run_id: &str, index: u32, task: &str) -> Self {
        AttemptRecord {
            schema: SCHEMA_VERSION.to_string(),
            attempt_id: format!("{run_id}#{index}"),
            run_id: run_id.to_string(),
            shard_id: None,
            index,
            task: task.to_string(),
            terminal: "unknown".to_string(),
            reward: None,
            wall_ms: None,
            graded: false,
            grading_status: None,
            model: None,
            binary_sha256: None,
            instrument_sha256: None,
            source_sha256: None,
            patch_sha256: None,
            chain_head: None,
            chain_verified: None,
            chain_count: None,
            events: None,
            started_at: None,
            finished_at: None,
        }
    }
}

/// One separately-reportable slice of a run's work.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShardRecord {
    /// The schema version.
    pub schema: String,
    /// `<run_id>@<index>`.
    pub shard_id: String,
    /// The run this shard belongs to.
    pub run_id: String,
    /// The shard's index inside the run.
    pub index: u32,
    /// What kind of shard ("task", "repository", "page", "target", ...).
    pub kind: String,
    /// Where the shard ran (a host, a repository, a tenant).
    pub host: Option<String>,
    /// The replica / partition index.
    pub replica: Option<String>,
    /// How the shard ended.
    pub status: String,
    /// How many items the shard covered.
    pub items: Option<u64>,
    /// When the shard started (unix seconds).
    pub started_at: Option<u64>,
    /// When the shard finished (unix seconds).
    pub finished_at: Option<u64>,
}

impl ShardRecord {
    /// A shard record with the schema stamped in.
    #[must_use]
    pub fn new(run_id: &str, index: u32, kind: &str) -> Self {
        ShardRecord {
            schema: SCHEMA_VERSION.to_string(),
            shard_id: format!("{run_id}@{index}"),
            run_id: run_id.to_string(),
            index,
            kind: kind.to_string(),
            host: None,
            replica: None,
            status: "unknown".to_string(),
            items: None,
            started_at: None,
            finished_at: None,
        }
    }
}

/// One file or blob the run produced or consumed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    /// The schema version.
    pub schema: String,
    /// `<owner id>/<role>#<n>`.
    pub artifact_id: String,
    /// The run or attempt the artifact belongs to.
    pub owner_id: String,
    /// What the artifact is ("events", "transcript", "patch", "result", "stdout", ...).
    pub role: String,
    /// The artifact's media type.
    pub media_type: String,
    /// How many bytes the artifact holds.
    pub bytes: u64,
    /// sha256 of the artifact's bytes.
    pub digest: String,
    /// The tamper-evident value the source published for it (a digest chain head, an ED25519
    /// signature). This is the **artifact integrity column** the brief asks for — not a second
    /// store, a column.
    pub integrity: Option<String>,
    /// The content address of the artifact's bytes in the lake's chunk store.
    pub chunk_hash: Option<String>,
    /// Where the artifact came from.
    pub source_path: Option<String>,
}

impl ArtifactRecord {
    /// An artifact record with the schema stamped in.
    #[must_use]
    pub fn new(owner_id: &str, role: &str, bytes: u64, digest: String) -> Self {
        ArtifactRecord {
            schema: SCHEMA_VERSION.to_string(),
            artifact_id: format!("{owner_id}/{role}"),
            owner_id: owner_id.to_string(),
            role: role.to_string(),
            media_type: "application/octet-stream".to_string(),
            bytes,
            digest,
            integrity: None,
            chunk_hash: None,
            source_path: None,
        }
    }
}

/// One measured number.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricRecord {
    /// The schema version.
    pub schema: String,
    /// `<owner id>|<name>`.
    pub metric_id: String,
    /// The run or attempt the metric belongs to.
    pub owner_id: String,
    /// The metric's name ("score", "cer", "cost_usd", "wall_ms", ...).
    pub name: String,
    /// The value.
    pub value: f64,
    /// The unit ("ratio", "percent", "usd", "ms", ...).
    pub unit: Option<String>,
    /// Whether a bigger value is better.
    pub higher_is_better: Option<bool>,
    /// Which record kind the metric was measured on ("run" or "attempt").
    pub owner_kind: String,
    /// The step the value was logged at (MLflow's `step`; `None` for a source with no steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<i64>,
    /// When the value was logged (unix milliseconds), when the source carries a timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
    /// A structured payload for a metric whose value is a headline number: a table profile's
    /// column summaries as canonical JSON, for example. Omitted when there is none, so an
    /// ordinary metric's canonical bytes are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<String>,
}

impl MetricRecord {
    /// A metric record with the schema stamped in.
    #[must_use]
    pub fn new(owner_id: &str, owner_kind: RecordKind, name: &str, value: f64) -> Self {
        MetricRecord {
            schema: SCHEMA_VERSION.to_string(),
            metric_id: format!("{owner_id}|{name}"),
            owner_id: owner_id.to_string(),
            name: name.to_string(),
            value,
            unit: None,
            higher_is_better: None,
            owner_kind: owner_kind.as_str().to_string(),
            step: None,
            timestamp_ms: None,
            payload: None,
        }
    }

    /// Attach the step and timestamp the value was logged at.
    #[must_use]
    pub fn with_step(mut self, step: i64, timestamp_ms: Option<u64>) -> Self {
        self.step = Some(step);
        self.timestamp_ms = timestamp_ms;
        self
    }

    /// Attach a structured payload (canonical JSON).
    #[must_use]
    pub fn with_payload(mut self, payload: impl Into<String>) -> Self {
        self.payload = Some(payload.into());
        self
    }
}

/// One key/value annotation on a run or attempt.
///
/// The fifth kind (metric) is a measurement; this is everything a tracking client attaches to a run that is not a
/// measurement and not a file: a **parameter** (part of the configuration), a **tag** (a label), or a **run-info
/// update** (status, end time, run name). Keeping them as records rather than mutating the run record is what makes
/// the log the write-ahead log for them too: an update is an event with its own id, so the latest one wins by rev and
/// nothing is rewritten in place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnnotationRecord {
    /// The schema version.
    pub schema: String,
    /// `<owner id>|<kind>|<key>|<value digest>`: a re-set to the same value is a no-op, a new value is a new event.
    pub annotation_id: String,
    /// The run or attempt the annotation belongs to.
    pub owner_id: String,
    /// What the annotation is: `param`, `tag`, or `info`.
    pub annotation: String,
    /// The key (`lr`, `mlflow.source.name`, `status`, ...).
    pub key: String,
    /// The value, as the client sent it.
    pub value: String,
}

impl AnnotationRecord {
    /// An annotation with the schema stamped in and an id derived from (owner, kind, key, value).
    #[must_use]
    pub fn new(owner_id: &str, annotation: &str, key: &str, value: &str) -> Self {
        let digest = sha256_hex(value.as_bytes());
        AnnotationRecord {
            schema: SCHEMA_VERSION.to_string(),
            annotation_id: format!("{owner_id}|{annotation}|{key}|{}", &digest[..16]),
            owner_id: owner_id.to_string(),
            annotation: annotation.to_string(),
            key: key.to_string(),
            value: value.to_string(),
        }
    }
}

/// One record of any kind, as the writer sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    /// A run.
    Run(RunRecord),
    /// An attempt.
    Attempt(AttemptRecord),
    /// A shard.
    Shard(ShardRecord),
    /// An artifact.
    Artifact(ArtifactRecord),
    /// A metric.
    Metric(MetricRecord),
    /// An annotation (parameter, tag, run-info update).
    Annotation(AnnotationRecord),
}

impl Record {
    /// The record's kind.
    #[must_use]
    pub fn kind(&self) -> RecordKind {
        match self {
            Record::Run(_) => RecordKind::Run,
            Record::Attempt(_) => RecordKind::Attempt,
            Record::Shard(_) => RecordKind::Shard,
            Record::Artifact(_) => RecordKind::Artifact,
            Record::Metric(_) => RecordKind::Metric,
            Record::Annotation(_) => RecordKind::Annotation,
        }
    }

    /// The record's own id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Record::Run(r) => &r.run_id,
            Record::Attempt(r) => &r.attempt_id,
            Record::Shard(r) => &r.shard_id,
            Record::Artifact(r) => &r.artifact_id,
            Record::Metric(r) => &r.metric_id,
            Record::Annotation(r) => &r.annotation_id,
        }
    }

    /// The canonical JSON bytes of the record — what the writer puts in the log and in the
    /// chunk store. Field order is the struct's, so the bytes are deterministic.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Parse a record back from its canonical JSON.
    #[must_use]
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }
}

/// The event-log id of a record: `<kind>/<id>` — unique inside a fingerprint's stream.
#[must_use]
pub fn event_id(record: &Record) -> String {
    format!("{}/{}", record.kind().as_str(), record.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fingerprint_is_format_blind_and_field_separated() {
        let a = Fingerprint::new("reasoning", "mmlu", "runner-a", "cfg", "ds");
        let b = Fingerprint::new("reasoning", "mmlu", "runner-a", "cfg", "ds");
        assert_eq!(a.key(), b.key(), "the same five fields are the same key");

        // A field boundary cannot be forged: moving a character across the separator changes the key.
        let c = Fingerprint::new("reasoning", "mmlu", "runner-a", "cfg", "ds");
        let d = Fingerprint::new("reasoning", "mmlu", "runner-a", "cfgd", "s");
        assert_ne!(c.key(), d.key());

        // An empty field is the sentinel, not a distinct empty key.
        assert_eq!(Fingerprint::new("s", "t", "m", "", "").config_digest, UNKNOWN);
        assert_eq!(Fingerprint::new("s", "t", "m", "", "").dataset_digest, UNKNOWN);
        assert_eq!(Fingerprint::new("s", "t", "m", "c", "d").suite, "s");
    }

    #[test]
    fn a_record_round_trips_through_its_canonical_json() {
        let fp = Fingerprint::new("suite", "target", "model", "cfg", "ds");
        let run = RunRecord::new("peregrine-agent:run-1".into(), &fp, "peregrine-agent", "artifacts/m1-demo");
        let record = Record::Run(run.clone());
        let bytes = record.to_json();
        assert_eq!(Record::from_json(&bytes), Some(record));
        assert_eq!(event_id(&Record::Run(run)), "run/peregrine-agent:run-1");
    }

    #[test]
    fn every_kind_has_a_namespaced_row_name() {
        let names: Vec<&str> = RecordKind::all().iter().map(|k| k.row_kind()).collect();
        assert_eq!(
            names,
            vec![
                "experiment.run",
                "experiment.attempt",
                "experiment.shard",
                "experiment.artifact",
                "experiment.metric",
                "experiment.annotation"
            ]
        );
    }
}

//! A run report: the metrics table and the query that produced it, as an artifact record.
//!
//! This is not a second artifact store. [`crate::experiment::schema::ArtifactRecord`] already
//! carries every artifact a run produces or consumes - its role, media type, byte count, sha256
//! digest and the content address of its bytes in the lake's chunk store. A report is that
//! record with `role = "report"`: the payload is a [`RunReport`] (the metrics table plus the
//! query that selected it), the digest is the payload's sha256, and `chunk_hash` is where the
//! bytes live. Re-writing the same report is a no-op (the artifact id ends in the payload's
//! digest, and the event log's append is idempotent by event id); a changed table is a new
//! record, so a run's report history is append-only like every other record kind.
//!
//! The report also renders as a chart through [`crate::viz`] - the same SVG the HTTP face
//! serves - so the artefact is readable without a viewer.

use serde::{Deserialize, Serialize};

use crate::experiment::schema::{sha256_hex, ArtifactRecord, Record, RecordKind, RunRecord};
use crate::experiment::writer::ExperimentRecordWriter;
use crate::viz::bar_chart_svg;

/// The report schema every payload carries.
pub const REPORT_SCHEMA: &str = "iotadb.run-report/1";

/// The artifact role a report is recorded under.
pub const REPORT_ROLE: &str = "report";

/// The media type of a report's payload.
pub const REPORT_MEDIA_TYPE: &str = "application/json";

/// One row of a report's metrics table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricRow {
    /// The metric's name, as the experiment record spells it ("score", "cer", "wall_ms").
    pub name: String,
    /// The measured value.
    pub value: f64,
    /// The unit, when the record has one ("ratio", "percent", "usd", "ms").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The step the value was logged at, when the record has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<i64>,
}

impl MetricRow {
    /// A row with just a name and a value.
    #[must_use]
    pub fn new(name: impl Into<String>, value: f64) -> Self {
        MetricRow {
            name: name.into(),
            value,
            unit: None,
            step: None,
        }
    }

    /// The row with a unit attached.
    #[must_use]
    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    /// The row with a step attached.
    #[must_use]
    pub fn with_step(mut self, step: i64) -> Self {
        self.step = Some(step);
        self
    }
}

impl From<&crate::experiment::schema::MetricRecord> for MetricRow {
    fn from(m: &crate::experiment::schema::MetricRecord) -> Self {
        MetricRow {
            name: m.name.clone(),
            value: m.value,
            unit: m.unit.clone(),
            step: m.step,
        }
    }
}

/// One run's report: the metrics table and the query that produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    /// The schema version.
    pub schema: String,
    /// The run the report describes.
    pub run_id: String,
    /// The run's fingerprint key - the stream its record lives in.
    pub fingerprint: String,
    /// The query that selected the table (the iotadb read, written so it can be re-run).
    pub query: String,
    /// The metrics table, in the order the query returned it.
    pub metrics: Vec<MetricRow>,
}

impl RunReport {
    /// A report with the schema stamped in.
    #[must_use]
    pub fn new(
        run_id: impl Into<String>,
        fingerprint: impl Into<String>,
        query: impl Into<String>,
        metrics: Vec<MetricRow>,
    ) -> Self {
        RunReport {
            schema: REPORT_SCHEMA.to_string(),
            run_id: run_id.into(),
            fingerprint: fingerprint.into(),
            query: query.into(),
            metrics,
        }
    }

    /// The canonical JSON bytes of the report - what the artifact record addresses.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Parse a report back from its canonical JSON.
    #[must_use]
    pub fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }

    /// The metrics table as `(name, value)` pairs - what a chart plots.
    #[must_use]
    pub fn metrics_table(&self) -> Vec<(String, f64)> {
        self.metrics
            .iter()
            .map(|m| (m.name.clone(), m.value))
            .collect()
    }

    /// The report as a bar chart: one bar per metric, the same SVG the HTTP face serves.
    #[must_use]
    pub fn chart_svg(&self) -> String {
        bar_chart_svg(
            &format!("run {} metrics", self.run_id),
            &self.metrics_table(),
        )
    }
}

impl ExperimentRecordWriter {
    /// The run record `run_id` names, read from the projection.
    fn run_record(&self, run_id: &str) -> Option<RunRecord> {
        let json = self.row(RecordKind::Run, run_id)?;
        match Record::from_json(json.as_bytes())? {
            Record::Run(run) => Some(run),
            _ => None,
        }
    }

    /// Write a run's report: its metrics table and the query that produced it, recorded as an
    /// artifact of the run.
    ///
    /// The bytes go into the lake's content-addressed chunk store first; the artifact record is
    /// then appended to the run's stream (the append is fsync-before-reply and idempotent by
    /// event id, so re-writing the same report writes nothing twice).
    ///
    /// # Errors
    /// Returns [`std::io::ErrorKind::NotFound`] when no run record carries `run_id`, and the
    /// write error when the lake or the event log cannot be written.
    pub fn write_run_report(
        &mut self,
        run_id: &str,
        query: &str,
        metrics: Vec<MetricRow>,
    ) -> std::io::Result<ArtifactRecord> {
        let run = self.run_record(run_id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no run record for {run_id}"),
            )
        })?;
        let report = RunReport::new(run_id, run.fingerprint.clone(), query, metrics);
        let bytes = report.to_json();
        let digest = sha256_hex(&bytes);
        let chunk_hash = self.put_artifact_bytes(&bytes);
        let mut artifact =
            ArtifactRecord::new(run_id, REPORT_ROLE, bytes.len() as u64, digest.clone());
        artifact.media_type = REPORT_MEDIA_TYPE.to_string();
        artifact.chunk_hash = Some(chunk_hash);
        // The digest in the id is what makes a changed table a new record and an unchanged one a no-op.
        artifact.artifact_id = format!("{run_id}/{REPORT_ROLE}#{}", &digest[..12]);
        self.append_records(&run.fingerprint, &[Record::Artifact(artifact.clone())])?;
        Ok(artifact)
    }

    /// Every report artifact the record holds for `run_id`, in log order.
    ///
    /// # Errors
    /// Returns an error when the event log cannot be read.
    pub fn run_reports(&self, run_id: &str) -> std::io::Result<Vec<ArtifactRecord>> {
        let mut out = Vec::new();
        for (_, record) in self.records_with_rev()? {
            if let Record::Artifact(a) = record {
                if a.owner_id == run_id && a.role == REPORT_ROLE {
                    out.push(a);
                }
            }
        }
        Ok(out)
    }

    /// A report's decoded payload, read back from the content address its artifact record carries.
    #[must_use]
    pub fn run_report(&self, artifact: &ArtifactRecord) -> Option<RunReport> {
        let chunk = artifact.chunk_hash.as_deref()?;
        RunReport::from_json(&self.artifact_bytes(chunk)?)
    }
}

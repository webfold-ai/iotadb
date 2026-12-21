//! The caretaker-evidence adapter: the ED25519-signed evidence stream.
//!
//! One JSONL file, one signed event per line:
//!
//! ```json
//! {"kind":"rank0_gate","ts":"2026-09-27T10:00:00Z","commit":"abc…","gate":"…","result":"pass",
//!  "tests_run":12,"tests_passed":12,"duration_ms":83,"runner":"…",
//!  "signing_key_id":"k1","signature":"hex…"}
//! ```
//!
//! The mapping: the **stream** is the run (an audit of one change over a period of time), each
//! signed event is an **attempt** at a control, each signed line is an **artifact** whose
//! integrity column is its **signature** (the same slot the peregrine digest chain occupies), the
//! events' repository/tenant partition is the **shard**, and every number the event carries is a
//! **metric**.
//!
//! The signature is carried, never verified: verification needs the signer's public key, which
//! lives in the operator's key registry, not in the stream. The record therefore states the
//! signature it saw and does not claim it was checked.

use std::path::{Path, PathBuf};

use crate::experiment::schema::{
    sha256_hex, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord,
    ShardRecord,
};
use crate::experiment::source::{
    as_bool, as_str, first_str, AdapterError, NormalizedRun, SourceAdapter, SourceArtifact,
    SourceFormat,
};

/// Reads a caretaker-evidence stream.
pub struct CaretakerAdapter;

impl SourceAdapter for CaretakerAdapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::CaretakerEvidence
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        let files = evidence_files(path)?;
        if files.is_empty() {
            return Err(AdapterError::Shape(format!(
                "{} holds no evidence streams",
                path.display()
            )));
        }
        let mut out = Vec::new();
        for file in files {
            out.push(absorb_stream(&file)?);
        }
        Ok(out)
    }
}

/// The evidence files: the file itself, or every `.jsonl` inside a directory.
fn evidence_files(path: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().map(|e| e == "jsonl").unwrap_or(false))
        .collect();
    files.sort();
    Ok(files)
}

/// Absorb one evidence stream.
fn absorb_stream(path: &Path) -> Result<NormalizedRun, AdapterError> {
    let text = std::fs::read_to_string(path)?;
    let stream_id = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "stream".to_string());
    let digest = &sha256_hex(text.as_bytes())[..12];
    let run_id = format!("caretaker-evidence:{stream_id}:{digest}");

    let mut events: Vec<serde_json::Value> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| AdapterError::Shape(format!("{}:{}: {e}", path.display(), n + 1)))?;
        events.push(v);
    }
    if events.is_empty() {
        return Err(AdapterError::Shape(format!(
            "{} holds no events",
            path.display()
        )));
    }

    // ── the identity of the audited change ─────────────────────────────────────────────────
    let repository =
        first_str(&events[0], &["repository_id"]).or_else(|| first_str(&events[0], &["tenant_id"]));
    let head = first_str(&events[0], &["head_sha"]).or_else(|| first_str(&events[0], &["commit"]));
    let policy = first_str(&events[0], &["policy_digest"])
        .or_else(|| first_str(&events[0], &["caretaker_policy_digest"]));
    let authorizer =
        first_str(&events[0], &["authorizer"]).or_else(|| first_str(&events[0], &["runner"]));
    let fingerprint = Fingerprint::new(
        "caretaker-evidence",
        repository.as_deref().unwrap_or("unknown"),
        authorizer.as_deref().unwrap_or("unknown"),
        policy.as_deref().unwrap_or("unknown"),
        head.as_deref().unwrap_or("unknown"),
    );

    let mut run = RunRecord::new(
        run_id.clone(),
        &fingerprint,
        SourceFormat::CaretakerEvidence.as_str(),
        &path.display().to_string(),
    );
    run.identity = Identity {
        mode: Some("signed-evidence".to_string()),
        ..Identity::default()
    };
    run.status = "completed".to_string();
    run.n_attempts = events.len() as u32;

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: Vec::new(),
    };

    // The shard: the repository/tenant the stream covers.
    if let Some(repo) = &repository {
        let mut shard = ShardRecord::new(&run_id, 0, "repository");
        shard.host = Some(repo.clone());
        shard.status = "completed".to_string();
        shard.items = Some(events.len() as u64);
        normalized.shards.push(shard);
    }

    for (i, event) in events.iter().enumerate() {
        let kind = as_str(event, "kind").unwrap_or_else(|| "unknown".to_string());
        let signing_key = as_str(event, "signing_key_id");
        let signature = as_str(event, "signature");

        let mut attempt = AttemptRecord::new(&run_id, i as u32, &kind);
        attempt.shard_id = normalized.shards.first().map(|s| s.shard_id.clone());
        attempt.terminal = event_terminal(event);
        attempt.graded = as_bool(event, "graded").unwrap_or(true);
        attempt.model = as_str(event, "authorizer").or_else(|| as_str(event, "runner"));
        attempt.started_at = event_ts(event);
        attempt.finished_at = attempt.started_at;
        if let Some(ts) = attempt.started_at {
            normalized.timeline.push(ts);
        }
        if let Some(head) = &signature {
            let integrity = match &signing_key {
                Some(k) => format!("{k}:{head}"),
                None => head.clone(),
            };
            attempt.chain_head = Some(integrity.clone());
            attempt.chain_verified = None; // the key registry is not in the stream: carried, not checked
            attempt.chain_count = Some(1);
        }
        normalized.attempts.push(attempt.clone());

        // The signed line is the artifact; its integrity column is the signature.
        let line = serde_json::to_vec(event).unwrap_or_default();
        let mut artifact = SourceArtifact::new("evidence-event", "application/json", line)
            .with_source_path(format!("{}#{}", path.display(), i + 1));
        artifact.integrity = signature.map(|s| match &signing_key {
            Some(k) => format!("{k}:{s}"),
            None => s,
        });
        normalized.artifacts.push(artifact);

        // Every number the event carries is a metric.
        if let Some(obj) = event.as_object() {
            for (name, value) in obj {
                if name == "ts" || name == "signature" || name == "signing_key_id" {
                    continue;
                }
                let number = match value {
                    serde_json::Value::Number(n) => n.as_f64(),
                    _ => None,
                };
                let Some(number) = number else { continue };
                let mut m =
                    MetricRecord::new(&attempt.attempt_id, RecordKind::Attempt, name, number);
                m.unit = Some("count".to_string());
                normalized.metrics.push(m);
            }
        }
    }

    // The stream's own numbers.
    let mut count = MetricRecord::new(&run_id, RecordKind::Run, "events", events.len() as f64);
    count.unit = Some("count".to_string());
    normalized.metrics.push(count);

    Ok(normalized)
}

/// How an event ended: its own verdict field, whatever it is called.
fn event_terminal(event: &serde_json::Value) -> String {
    for key in [
        "result",
        "decision",
        "outcome",
        "allowed",
        "status",
        "rejection",
    ] {
        if let Some(v) = event.get(key) {
            match v {
                serde_json::Value::String(s) => return s.clone(),
                serde_json::Value::Bool(b) => return b.to_string(),
                serde_json::Value::Number(n) => return n.to_string(),
                _ => {}
            }
        }
    }
    "unknown".to_string()
}

/// The event's timestamp, in unix seconds.
fn event_ts(event: &serde_json::Value) -> Option<u64> {
    let ts = as_str(event, "ts")?;
    chrono::DateTime::parse_from_rfc3339(&ts)
        .ok()
        .map(|dt| dt.timestamp().max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_ends_on_its_own_verdict_field() {
        let v: serde_json::Value =
            serde_json::from_str(r#"{"kind":"authorizer_verdict","decision":"deny"}"#).unwrap();
        assert_eq!(event_terminal(&v), "deny");
        let v: serde_json::Value =
            serde_json::from_str(r#"{"kind":"review_policy_decision","allowed":false}"#).unwrap();
        assert_eq!(event_terminal(&v), "false");
        let v: serde_json::Value = serde_json::from_str(r#"{"kind":"x"}"#).unwrap();
        assert_eq!(event_terminal(&v), "unknown");
    }
}

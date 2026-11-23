//! The agent-evals adapter: one `MetricsReport` per benchmark run.
//!
//! `agent_evals run <bench> --dataset <path>` prints a `key=value` table and then the report
//! itself after a `---METRICS_REPORT---` marker:
//!
//! ```text
//! dataset=/data/mmlu.test.jsonl
//! benchmark=mmlu family=reasoning
//! cases=200 matched=160 skipped=0
//! accuracy=0.800000
//! ---METRICS_REPORT---
//! {"benchmark_id":"mmlu","runner":"webfold_memorybench","queries":200,…,"samples":[…]}
//! ```
//!
//! The mapping: the report is the **run**, the report's per-query samples are the **attempts**
//! (one evaluation of one case), the report's own file is the **artifact**, and the report's
//! numbers are the **metrics**. The dataset digest comes from the dataset the stdout names, when
//! that file is still on disk — otherwise it is the `unknown` sentinel.

use std::path::{Path, PathBuf};

use crate::experiment::adapters::{config_digest, file_digest, meta_for, parse_kv};
use crate::experiment::schema::{
    AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord, sha256_hex,
};
use crate::experiment::source::{
    AdapterError, NormalizedRun, SourceAdapter, SourceArtifact, SourceFormat, as_f64, as_str, as_u64, first_str,
};

/// The marker the harness prints before the JSON report.
const REPORT_MARKER: &str = "---METRICS_REPORT---";

/// Reads an agent-evals run's captured stdout.
pub struct AgentEvalsAdapter;

impl SourceAdapter for AgentEvalsAdapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::AgentEvals
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        let files = report_files(path)?;
        if files.is_empty() {
            return Err(AdapterError::Shape(format!("{} holds no agent-evals reports", path.display())));
        }
        files.iter().map(|f| absorb_report(f)).collect()
    }
}

/// The report files: the file itself, or every file in a directory.
fn report_files(path: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    Ok(files)
}

/// Absorb one captured stdout.
fn absorb_report(path: &Path) -> Result<NormalizedRun, AdapterError> {
    let text = std::fs::read_to_string(path)?;
    let report = match text.split_once(REPORT_MARKER) {
        Some((_, rest)) => {
            let json = rest.trim();
            let json = json.lines().next().unwrap_or("");
            serde_json::from_str::<serde_json::Value>(json)
                .map_err(|e| AdapterError::Shape(format!("{}: report json: {e}", path.display())))?
        }
        None => serde_json::from_str::<serde_json::Value>(text.trim())
            .map_err(|e| AdapterError::Shape(format!("{}: {e}", path.display())))?,
    };

    let kv = parse_kv(&text);
    let get = |k: &str| kv.iter().find(|p| p.key == k).map(|p| p.value.clone());

    let benchmark = first_str(&report, &["benchmark_id"]).or_else(|| get("benchmark")).unwrap_or_else(|| "unknown".to_string());
    let family = get("family").unwrap_or_else(|| "unknown".to_string());
    let runner = first_str(&report, &["runner"]).unwrap_or_else(|| "unknown".to_string());
    let dataset_path = get("dataset");
    let root = path.parent().unwrap_or(Path::new("."));
    let meta = meta_for(path, root);
    let dataset_path = meta
        .as_ref()
        .and_then(|m| m.get("dataset"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or(dataset_path);
    let dataset_digest = dataset_path.as_deref().and_then(|p| file_digest(Path::new(p))).unwrap_or_else(|| "unknown".to_string());
    let config_digest = config_digest(meta.as_ref());
    let fingerprint = Fingerprint::new(&family, &benchmark, &runner, &config_digest, &dataset_digest);

    let stem = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "run".to_string());
    let digest = &sha256_hex(text.as_bytes())[..12];
    let run_id = format!("agent-evals:{stem}:{digest}");
    let mut run = RunRecord::new(run_id.clone(), &fingerprint, SourceFormat::AgentEvals.as_str(), &path.display().to_string());
    run.identity = Identity { mode: get("mode"), ..Identity::default() };
    run.score_units = Some("ratio".to_string());
    if let Some(acc) = get("accuracy").and_then(|v| v.parse::<f64>().ok()) {
        run.score = Some(acc);
    }
    if let Some(queries) = as_u64(&report, "queries") {
        run.n_attempts = queries as u32;
    }

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        timeline: Vec::new(),
    };

    // The captured stdout is the artifact.
    normalized.artifacts.push(
        SourceArtifact::new("stdout", "text/plain", text.clone().into_bytes()).with_source_path(path.display().to_string()),
    );

    // The report's own counters.
    for (key, name) in [
        ("queries", "queries"),
        ("queries_correct", "queries_correct"),
        ("queries_scored", "queries_scored"),
    ] {
        if let Some(v) = as_u64(&report, key) {
            let mut m = MetricRecord::new(&run_id, RecordKind::Run, name, v as f64);
            m.unit = Some("count".to_string());
            normalized.metrics.push(m);
        }
    }
    if let Some(acc) = normalized.run.score {
        let mut m = MetricRecord::new(&run_id, RecordKind::Run, "accuracy", acc);
        m.unit = Some("ratio".to_string());
        m.higher_is_better = Some(true);
        normalized.metrics.push(m);
    }

    // The phases, the tokens, the tools and the system usage: every number the report carries.
    for section in ["phases", "tokens", "tools", "system"] {
        let Some(obj) = report.get(section).and_then(|s| s.as_object()) else { continue };
        for (name, value) in obj {
            let Some(number) = value.as_f64() else { continue };
            let mut m = MetricRecord::new(&run_id, RecordKind::Run, &format!("{section}_{name}"), number);
            m.unit = Some("count".to_string());
            normalized.metrics.push(m);
        }
    }

    // The per-query samples are the attempts.
    let mut index = 0u32;
    if let Some(samples) = report.get("samples").and_then(|s| s.as_array()) {
        for sample in samples {
            let kind = as_str(sample, "kind").unwrap_or_else(|| "sample".to_string());
            let label = as_str(sample, "label").unwrap_or_default();
            if !label.starts_with("q=") {
                // A process-global sample (indexing, wall clock) stays a run-level metric.
                if let Some(value) = as_f64(sample, "value") {
                    let mut m = MetricRecord::new(&run_id, RecordKind::Run, &kind, value);
                    m.unit = Some("count".to_string());
                    normalized.metrics.push(m);
                }
                continue;
            }
            let mut attempt = AttemptRecord::new(&run_id, index, &label);
            attempt.terminal = "completed".to_string();
            attempt.graded = true;
            attempt.model = Some(runner.clone());
            normalized.attempts.push(attempt.clone());
            if let Some(value) = as_f64(sample, "value") {
                let mut m = MetricRecord::new(&attempt.attempt_id, RecordKind::Attempt, &kind, value);
                m.unit = Some("ms".to_string());
                normalized.metrics.push(m);
            }
            index += 1;
        }
    }

    // The dataset is an artifact too, when it is still on disk.
    if let Some(ds) = dataset_path.as_deref() {
        let ds_path = Path::new(ds);
        if ds_path.is_file() {
            if let Ok(bytes) = std::fs::read(ds_path) {
                normalized.artifacts.push(
                    SourceArtifact::new("dataset", "application/x-ndjson", bytes)
                        .with_source_path(ds_path.display().to_string())
                        .with_integrity(dataset_digest.clone()),
                );
            }
        }
    }

    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_is_read_from_after_the_marker() {
        let text = "dataset=/tmp/x.jsonl\nbenchmark=mmlu family=reasoning\naccuracy=0.500000\n---METRICS_REPORT---\n{\"benchmark_id\":\"mmlu\",\"runner\":\"r\",\"queries\":2,\"queries_correct\":1,\"queries_scored\":2}\n";
        let (_, rest) = text.split_once(REPORT_MARKER).unwrap();
        let json = rest.trim().lines().next().unwrap();
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["benchmark_id"], "mmlu");
        assert_eq!(v["queries"], 2);
    }
}

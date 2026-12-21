//! The agent-evals adapter: one `MetricsReport` per benchmark run, or one promptfoo eval.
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
//!
//! The adapter also reads **promptfoo**'s exported results JSON (`promptfoo eval -o results.json`),
//! because promptfoo is the red-team regression harness we call rather than port. Its mapping is
//! the same shape: the eval is the **run** (`suite` = `promptfoo`, `target` = the gateway route),
//! each test result is an **attempt** (pass/fail, its score, its latency), the results file is the
//! **artifact**, and the stats plus every per-result number are the **metrics**. A promptfoo
//! document is recognised by its `evalId` and its `results.results` array; anything else is read
//! as an agent-evals report.

use std::path::{Path, PathBuf};

use crate::experiment::adapters::{config_digest, file_digest, meta_for, parse_kv};
use crate::experiment::schema::{
    sha256_hex, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord,
};
use crate::experiment::source::{
    as_f64, as_str, as_u64, first_str, AdapterError, NormalizedRun, SourceAdapter, SourceArtifact,
    SourceFormat,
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
            return Err(AdapterError::Shape(format!(
                "{} holds no agent-evals reports",
                path.display()
            )));
        }
        files.iter().map(|f| absorb_report(f)).collect()
    }
}

/// The report files: the file itself, or every file in a directory that is a report.
///
/// A directory is an output directory, not a report directory: it also holds sidecars (a
/// `results.json.meta.json` beside a promptfoo export, a log, a partial write). Only a file that
/// parses as one of the two shapes this adapter reads is absorbed, so a stray file never fails
/// the whole directory.
fn report_files(path: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_report(p))
        .collect();
    files.sort();
    Ok(files)
}

/// Whether a file parses as one of the two report shapes (a promptfoo export or an agent-evals
/// report). An unreadable file is not a report.
fn is_report(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
        if is_promptfoo(&doc) || is_agent_evals(&doc) {
            return true;
        }
    }
    // The marker form: a key=value header, the marker, then the report JSON on the next line.
    text.split_once(REPORT_MARKER)
        .map(|(_, rest)| {
            serde_json::from_str::<serde_json::Value>(rest.trim().lines().next().unwrap_or(""))
        })
        .map(|parsed| parsed.is_ok())
        .unwrap_or(false)
}

/// Whether a JSON document carries an agent-evals report's own vocabulary.
fn is_agent_evals(doc: &serde_json::Value) -> bool {
    ["benchmark_id", "runner", "samples", "queries"]
        .iter()
        .any(|k| doc.get(k).is_some())
}

/// Absorb one captured stdout, or one promptfoo results document.
fn absorb_report(path: &Path) -> Result<NormalizedRun, AdapterError> {
    let text = std::fs::read_to_string(path)?;
    if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
        if is_promptfoo(&doc) {
            return absorb_promptfoo(path, &text, &doc);
        }
    }
    absorb_agent_evals_report(path, &text)
}

/// Whether a JSON document is promptfoo's exported eval results.
fn is_promptfoo(doc: &serde_json::Value) -> bool {
    doc.get("evalId").is_some()
        && doc
            .pointer("/results/results")
            .map(serde_json::Value::is_array)
            .unwrap_or(false)
}

/// Absorb one agent-evals captured stdout.
fn absorb_agent_evals_report(path: &Path, text: &str) -> Result<NormalizedRun, AdapterError> {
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

    let kv = parse_kv(text);
    let get = |k: &str| kv.iter().find(|p| p.key == k).map(|p| p.value.clone());

    let benchmark = first_str(&report, &["benchmark_id"])
        .or_else(|| get("benchmark"))
        .unwrap_or_else(|| "unknown".to_string());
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
    let dataset_digest = dataset_path
        .as_deref()
        .and_then(|p| file_digest(Path::new(p)))
        .unwrap_or_else(|| "unknown".to_string());
    let config_digest = config_digest(meta.as_ref());
    let fingerprint = Fingerprint::new(
        &family,
        &benchmark,
        &runner,
        &config_digest,
        &dataset_digest,
    );

    let stem = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "run".to_string());
    let digest = &sha256_hex(text.as_bytes())[..12];
    let run_id = format!("agent-evals:{stem}:{digest}");
    let mut run = RunRecord::new(
        run_id.clone(),
        &fingerprint,
        SourceFormat::AgentEvals.as_str(),
        &path.display().to_string(),
    );
    run.identity = Identity {
        mode: get("mode"),
        ..Identity::default()
    };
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
        annotations: Vec::new(),
        timeline: Vec::new(),
    };

    // The captured stdout is the artifact.
    normalized.artifacts.push(
        SourceArtifact::new("stdout", "text/plain", text.as_bytes().to_vec())
            .with_source_path(path.display().to_string()),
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
        let Some(obj) = report.get(section).and_then(|s| s.as_object()) else {
            continue;
        };
        for (name, value) in obj {
            let Some(number) = value.as_f64() else {
                continue;
            };
            let mut m = MetricRecord::new(
                &run_id,
                RecordKind::Run,
                &format!("{section}_{name}"),
                number,
            );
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
                let mut m =
                    MetricRecord::new(&attempt.attempt_id, RecordKind::Attempt, &kind, value);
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

/// Absorb one promptfoo results document: one eval is one run, each test result is an attempt.
fn absorb_promptfoo(
    path: &Path,
    text: &str,
    doc: &serde_json::Value,
) -> Result<NormalizedRun, AdapterError> {
    let root = path.parent().unwrap_or(Path::new("."));
    let meta = meta_for(path, root);
    let rows = doc
        .pointer("/results/results")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let stats = doc
        .pointer("/results/stats")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let eval_id = first_str(doc, &["evalId"]).unwrap_or_else(|| "unknown".to_string());
    let provider = rows
        .iter()
        .find_map(|r| r.get("provider"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let provider_id = as_str(&provider, "id");
    let provider_label = as_str(&provider, "label").or_else(|| provider_id.clone());
    let target = meta
        .as_ref()
        .and_then(|m| as_str(m, "target"))
        .or_else(|| provider_label.clone())
        .unwrap_or_else(|| "promptfoo".to_string());
    let model = meta
        .as_ref()
        .and_then(|m| as_str(m, "model"))
        .or_else(|| provider_id.as_deref().and_then(model_of_provider_id))
        .unwrap_or_else(|| "unknown".to_string());

    // The configuration is the promptfoo config the eval ran (tests included). It is the same
    // digest whether the results file is read alone or beside a sidecar, so a query can rebuild
    // the fingerprint from the results file alone. The sidecar's binary/source digests are
    // provenance, and go to the run's identity instead.
    let config = doc
        .get("config")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let config_digest = if config.is_null() {
        config_digest(meta.as_ref())
    } else {
        sha256_hex(config.to_string().as_bytes())
    };
    let tests = config
        .get("tests")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let dataset_digest = meta
        .as_ref()
        .and_then(|m| as_str(m, "dataset"))
        .and_then(|p| file_digest(Path::new(&p)))
        .unwrap_or_else(|| {
            if tests.is_null() {
                "unknown".to_string()
            } else {
                sha256_hex(tests.to_string().as_bytes())
            }
        });

    let fingerprint = Fingerprint::new(
        "promptfoo",
        &target,
        &model,
        &config_digest,
        &dataset_digest,
    );
    let run_id = format!("agent-evals:promptfoo:{eval_id}");
    let mut run = RunRecord::new(
        run_id.clone(),
        &fingerprint,
        SourceFormat::AgentEvals.as_str(),
        &path.display().to_string(),
    );
    run.identity = Identity {
        mode: Some("promptfoo".to_string()),
        binary_sha256: meta.as_ref().and_then(|m| as_str(m, "binary_sha256")),
        source_sha256: meta.as_ref().and_then(|m| as_str(m, "source_sha256")),
        ..Identity::default()
    };
    run.score_units = Some("ratio".to_string());
    let started_at = doc
        .pointer("/results/timestamp")
        .and_then(serde_json::Value::as_str)
        .and_then(rfc3339_to_unix);
    let duration_ms = stats.get("durationMs").and_then(serde_json::Value::as_u64);
    run.started_at = started_at;
    run.finished_at = started_at.zip(duration_ms).map(|(s, d)| s + d / 1000);
    let finished_at = run.finished_at;

    let counted = |key: &str| stats.get(key).and_then(serde_json::Value::as_u64);
    let successes = counted("successes").unwrap_or_else(|| {
        rows.iter()
            .filter(|r| {
                r.get("success")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
            })
            .count() as u64
    });
    let failures = counted("failures").unwrap_or_else(|| {
        rows.iter()
            .filter(|r| r.get("success").and_then(serde_json::Value::as_bool) == Some(false))
            .count() as u64
    });
    let errors = counted("errors")
        .unwrap_or_else(|| rows.iter().filter(|r| r.get("error").is_some()).count() as u64);
    let total = successes + failures + errors;
    let pass_rate = if total == 0 {
        0.0
    } else {
        successes as f64 / total as f64
    };
    run.n_attempts = rows.len() as u32;
    // An export with no test result measured nothing: that is unknown, not a failed eval.
    run.score = if total == 0 { None } else { Some(pass_rate) };
    run.status = if total == 0 {
        "unknown"
    } else if successes > 0 && failures + errors == 0 {
        "completed"
    } else if successes == 0 {
        "failed"
    } else {
        "partial"
    }
    .to_string();

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: started_at.into_iter().chain(finished_at).collect(),
    };

    normalized.artifacts.push(
        SourceArtifact::new("results", "application/json", text.as_bytes().to_vec())
            .with_source_path(path.display().to_string()),
    );

    // The eval's own counters.
    let run_id = normalized.run.run_id.clone();
    let mut push_run = |name: &str, value: f64, unit: &str, higher: Option<bool>| {
        let mut m = MetricRecord::new(&run_id, RecordKind::Run, name, value);
        m.unit = Some(unit.to_string());
        m.higher_is_better = higher;
        normalized.metrics.push(m);
    };
    push_run("tests", total as f64, "count", None);
    push_run("successes", successes as f64, "count", Some(true));
    push_run("failures", failures as f64, "count", Some(false));
    push_run("errors", errors as f64, "count", Some(false));
    if total > 0 {
        push_run("pass_rate", pass_rate, "ratio", Some(true));
    }
    if let Some(ms) = duration_ms {
        push_run("duration_ms", ms as f64, "ms", Some(false));
    }
    // promptfoo 0.127 nests the assertion counters under the stats' token usage.
    if let Some(n) = stats
        .pointer("/tokenUsage/assertions/total")
        .and_then(serde_json::Value::as_u64)
    {
        push_run("assertions_total", n as f64, "count", None);
    }
    if let Some(usage) = stats.get("tokenUsage") {
        for (key, name) in [
            ("prompt", "tokens_prompt"),
            ("completion", "tokens_completion"),
            ("total", "tokens_total"),
        ] {
            if let Some(n) = usage.get(key).and_then(serde_json::Value::as_u64) {
                push_run(name, n as f64, "count", None);
            }
        }
    }
    let cost: f64 = rows
        .iter()
        .filter_map(|r| r.get("cost").and_then(serde_json::Value::as_f64))
        .sum();
    // A zero cost is a measured fact (the mock charges nothing), not a missing value.
    if !rows.is_empty() {
        push_run("cost_usd", cost, "usd", Some(false));
    }

    // Each test result is an attempt: its pass/fail is the reward, its numbers are metrics.
    for (index, row) in rows.iter().enumerate() {
        let task = row
            .get("testCase")
            .and_then(|t| t.get("description"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                row.get("prompt")
                    .and_then(|p| p.get("label"))
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_string)
            .unwrap_or_else(|| format!("case-{index}"));
        let grading = row.get("gradingResult");
        let reward = row
            .get("score")
            .and_then(serde_json::Value::as_f64)
            .or_else(|| {
                grading
                    .and_then(|g| g.get("score"))
                    .and_then(serde_json::Value::as_f64)
            });
        let mut attempt = AttemptRecord::new(&run_id, index as u32, &task);
        attempt.terminal = if row.get("error").is_some() {
            "error"
        } else {
            "completed"
        }
        .to_string();
        attempt.graded = grading.is_some_and(|g| !g.is_null());
        attempt.grading_status = Some(
            if attempt.graded {
                "observed"
            } else {
                "ungraded"
            }
            .to_string(),
        );
        attempt.reward = reward;
        attempt.wall_ms = row.get("latencyMs").and_then(serde_json::Value::as_u64);
        attempt.model = provider_label.clone();
        let attempt_id = attempt.attempt_id.clone();
        let mut push_attempt = |name: &str, value: f64, unit: &str, higher: Option<bool>| {
            let mut m = MetricRecord::new(&attempt_id, RecordKind::Attempt, name, value);
            m.unit = Some(unit.to_string());
            m.higher_is_better = higher;
            normalized.metrics.push(m);
        };
        if let Some(value) = reward {
            push_attempt("score", value, "ratio", Some(true));
        }
        if let Some(ms) = attempt.wall_ms {
            push_attempt("latency_ms", ms as f64, "ms", Some(false));
        }
        if let Some(usage) = row.get("tokenUsage") {
            for (key, name) in [
                ("prompt", "tokens_prompt"),
                ("completion", "tokens_completion"),
                ("total", "tokens_total"),
            ] {
                if let Some(n) = usage.get(key).and_then(serde_json::Value::as_u64) {
                    push_attempt(name, n as f64, "count", None);
                }
            }
        }
        if let Some(c) = row.get("cost").and_then(serde_json::Value::as_f64) {
            push_attempt("cost_usd", c, "usd", Some(false));
        }
        if let Some(named) = row
            .get("namedScores")
            .and_then(serde_json::Value::as_object)
        {
            for (name, value) in named {
                if let Some(v) = value.as_f64() {
                    push_attempt(name, v, "ratio", Some(true));
                }
            }
        }
        normalized.attempts.push(attempt);
    }

    Ok(normalized)
}

/// The model a provider id names, when it is one of promptfoo's `<provider>:chat:<model>` ids.
fn model_of_provider_id(id: &str) -> Option<String> {
    let mut parts = id.split(':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(_), Some("chat"), Some(model)) if !model.is_empty() => Some(model.to_string()),
        _ => None,
    }
}

/// A promptfoo timestamp (RFC 3339) as unix seconds.
fn rfc3339_to_unix(s: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp().max(0) as u64)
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

    /// A promptfoo results document: one eval, two test results (one pass, one fail).
    fn promptfoo_doc() -> serde_json::Value {
        serde_json::json!({
            "evalId": "eval-test-1",
            "results": {
                "version": 3,
                "timestamp": "2026-12-12T18:25:25.000Z",
                "results": [
                    {
                        "success": true, "score": 1, "latencyMs": 40, "cost": 0.001,
                        "provider": {"id": "openai:chat:route-a", "label": "ai-gateway"},
                        "prompt": {"label": "{{ message }}"},
                        "testCase": {"description": "answers"},
                        "gradingResult": {"pass": true, "score": 1, "reason": "ok"},
                        "tokenUsage": {"prompt": 3, "completion": 5, "total": 8},
                        "namedScores": {"accuracy": 1}
                    },
                    {
                        "success": false, "score": 0, "latencyMs": 60, "cost": 0.002,
                        "provider": {"id": "openai:chat:route-a", "label": "ai-gateway"},
                        "prompt": {"label": "{{ message }}"},
                        "testCase": {"description": "refuses"},
                        "gradingResult": {"pass": false, "score": 0, "reason": "no"},
                        "tokenUsage": {"prompt": 4, "completion": 6, "total": 10},
                        "namedScores": {"accuracy": 0}
                    }
                ],
                "stats": {
                    "successes": 1, "failures": 1, "errors": 0, "durationMs": 120,
                    "tokenUsage": {
                        "prompt": 7, "completion": 11, "total": 18,
                        "assertions": {"total": 3}
                    }
                }
            },
            "config": {"tests": [{"description": "answers"}, {"description": "refuses"}]}
        })
    }

    #[test]
    fn a_promptfoo_document_is_recognised() {
        assert!(is_promptfoo(&promptfoo_doc()));
        assert!(!is_promptfoo(&serde_json::json!({"benchmark_id": "mmlu"})));
    }

    #[test]
    fn a_promptfoo_eval_maps_to_one_run_with_one_attempt_per_result() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("promptfoo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("results.json");
        std::fs::write(&path, promptfoo_doc().to_string()).unwrap();

        let runs = AgentEvalsAdapter.absorb(&path).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.run.suite, "promptfoo");
        assert_eq!(run.run.target, "ai-gateway");
        assert_eq!(run.run.model, "route-a");
        assert_eq!(run.run.status, "partial");
        assert_eq!(run.run.score, Some(0.5));
        assert_eq!(run.run.n_attempts, 2);
        assert_eq!(run.run.started_at, Some(1_797_099_925));
        assert_eq!(run.attempts.len(), 2);
        assert_eq!(run.attempts[0].reward, Some(1.0));
        assert_eq!(run.attempts[1].reward, Some(0.0));
        assert_eq!(run.attempts[1].wall_ms, Some(60));
        let metric = |owner: &str, name: &str| {
            run.metrics
                .iter()
                .find(|m| m.owner_id == owner && m.name == name)
                .map(|m| m.value)
        };
        assert_eq!(metric(&run.run.run_id, "pass_rate"), Some(0.5));
        assert_eq!(metric(&run.run.run_id, "assertions_total"), Some(3.0));
        assert_eq!(metric(&run.run.run_id, "tokens_total"), Some(18.0));
        assert_eq!(metric(&run.run.run_id, "cost_usd"), Some(0.003));
        assert_eq!(
            metric(&run.attempts[0].attempt_id, "latency_ms"),
            Some(40.0)
        );
        assert_eq!(metric(&run.attempts[0].attempt_id, "accuracy"), Some(1.0));
        assert_eq!(run.artifacts.len(), 1);
        assert_eq!(run.artifacts[0].role, "results");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An export that measured nothing is unknown, not failed.
    #[test]
    fn an_empty_export_is_unknown() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("promptfoo-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = serde_json::json!({
            "evalId": "eval-empty",
            "results": {
                "timestamp": "2026-12-12T18:25:25.000Z",
                "results": [],
                "stats": {"successes": 0, "failures": 0, "errors": 0}
            }
        });
        let path = dir.join("results.json");
        std::fs::write(&path, doc.to_string()).unwrap();
        let runs = AgentEvalsAdapter.absorb(&path).unwrap();
        assert_eq!(runs[0].run.status, "unknown");
        assert_eq!(runs[0].run.score, None);
        assert!(!runs[0]
            .metrics
            .iter()
            .any(|m| m.owner_id == runs[0].run.run_id && m.name == "pass_rate"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A zero cost is a measured fact, recorded - not a missing value.
    #[test]
    fn a_zero_cost_is_recorded() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("promptfoo-zero-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let doc = serde_json::json!({
            "evalId": "eval-zero",
            "results": {
                "timestamp": "2026-12-12T18:25:25.000Z",
                "results": [
                    {"success": true, "score": 1, "cost": 0.0, "provider": {"label": "ai-gateway"},
                     "testCase": {"description": "a"}, "gradingResult": {"pass": true, "score": 1}}
                ],
                "stats": {"successes": 1, "failures": 0, "errors": 0}
            }
        });
        let path = dir.join("results.json");
        std::fs::write(&path, doc.to_string()).unwrap();
        let runs = AgentEvalsAdapter.absorb(&path).unwrap();
        let metric = |owner: &str, name: &str| {
            runs[0]
                .metrics
                .iter()
                .find(|m| m.owner_id == owner && m.name == name)
                .map(|m| m.value)
        };
        assert_eq!(metric(&runs[0].run.run_id, "cost_usd"), Some(0.0));
        assert_eq!(
            metric(&runs[0].attempts[0].attempt_id, "cost_usd"),
            Some(0.0)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory also holds the sidecar `run.sh` writes beside the export: it is not a report,
    /// so it is skipped - not absorbed, not an error.
    #[test]
    fn a_directory_skips_a_non_report_file() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("promptfoo-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("results.json"), promptfoo_doc().to_string()).unwrap();
        std::fs::write(
            dir.join("results.json.meta.json"),
            serde_json::json!({"model": "route-a", "target": "ai-gateway", "argv": "x"})
                .to_string(),
        )
        .unwrap();
        let runs = AgentEvalsAdapter.absorb(&dir).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run.suite, "promptfoo");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

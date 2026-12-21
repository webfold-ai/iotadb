//! The MLflow adapter: MLflow's file store (`mlruns/`) as one more historical format.
//!
//! MLflow writes a run as a directory:
//!
//! ```text
//! mlruns/<experiment_id>/meta.yaml          name, artifact_location
//! mlruns/<experiment_id>/<run_id>/meta.yaml run_id, experiment_id, status, start/end time, tags
//! mlruns/<experiment_id>/<run_id>/params/<key>      the value, verbatim
//! mlruns/<experiment_id>/<run_id>/metrics/<key>     one "timestamp value step" per line
//! mlruns/<experiment_id>/<run_id>/tags/<key>        the value, verbatim
//! mlruns/<experiment_id>/<run_id>/artifacts/...     the files
//! mlruns/<experiment_id>/<run_id>/inputs/<id>/dataset.json  digest and source
//! ```
//!
//! The mapping is the same one the tracking HTTP face uses:
//!
//! - the experiment is the **suite**;
//! - the run is a [`RunRecord`], its `mlflow.parentRunId`-tagged children are **attempts**;
//! - every `metrics/<key>` line is a [`MetricRecord`] carrying MLflow's own step and timestamp;
//! - every `params/<key>` is the run's configuration (and feeds `config_digest`);
//! - every file under `artifacts/` is a [`SourceArtifact`], its bytes sealed into the lake.
//!
//! `meta.yaml` is the only YAML this reads, and only the scalar/list shape MLflow writes, so the
//! adapter needs no YAML dependency (the same choice the other adapters make: read exactly the
//! shape of the format, refuse the rest with [`AdapterError::Shape`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::experiment::mlflow::fingerprint;
use crate::experiment::schema::{
    sha256_hex, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord,
};
use crate::experiment::source::{
    AdapterError, NormalizedRun, SourceAdapter, SourceArtifact, SourceFormat,
};

/// Reads an MLflow file store.
pub struct MlflowAdapter;

impl SourceAdapter for MlflowAdapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::Mlflow
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        let mut found = Vec::new();
        walk(path, None, &mut found)?;
        if found.is_empty() {
            return Err(AdapterError::Shape(format!(
                "{} holds no MLflow run directories",
                path.display()
            )));
        }
        Ok(assemble(found))
    }
}

/// One run read off disk, before nested runs are attached to their parents.
struct ParsedRun {
    dir: PathBuf,
    mlflow_run_id: String,
    experiment: String,
    status: String,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    tags: BTreeMap<String, String>,
    params: BTreeMap<String, String>,
    metrics: Vec<MetricRecord>,
    artifacts: Vec<SourceArtifact>,
    dataset: Option<String>,
    run_name: String,
    parent: Option<String>,
}

/// Walk `dir`, tracking the experiment name of the nearest experiment-level `meta.yaml`.
fn walk(
    dir: &Path,
    experiment: Option<String>,
    out: &mut Vec<ParsedRun>,
) -> Result<(), AdapterError> {
    let meta = dir.join("meta.yaml");
    let mut experiment = experiment;
    if meta.is_file() {
        let (scalars, tags) = parse_meta(&std::fs::read_to_string(&meta)?);
        if let Some(run_id) = scalars.get("run_id").filter(|s| !s.is_empty()).cloned() {
            out.push(read_run(
                dir,
                run_id,
                experiment.unwrap_or_else(|| "mlflow".to_string()),
                scalars,
                tags,
            )?);
            return Ok(());
        }
        if let Some(name) = scalars.get("name").filter(|s| !s.is_empty()) {
            experiment = Some(name.clone());
        }
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        // The run's own payload directories are not run directories.
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if matches!(
            name.as_str(),
            "artifacts" | "metrics" | "params" | "tags" | "inputs"
        ) {
            continue;
        }
        walk(&path, experiment.clone(), out)?;
    }
    Ok(())
}

/// Read one run directory.
fn read_run(
    dir: &Path,
    mlflow_run_id: String,
    experiment: String,
    scalars: BTreeMap<String, String>,
    meta_tags: Vec<(String, String)>,
) -> Result<ParsedRun, AdapterError> {
    let mut tags: BTreeMap<String, String> = meta_tags.into_iter().collect();
    for (key, value) in read_flat(&dir.join("tags"))? {
        tags.insert(key, value);
    }
    let params = read_flat(&dir.join("params"))?;
    let metrics = read_metrics(&dir.join("metrics"), &mlflow_run_id)?;
    let artifacts = read_artifacts(&dir.join("artifacts"), &mlflow_run_id)?;
    // The inputs digest only: the tag fallback lives in the canonical identity, so both faces
    // apply it the same way.
    let dataset = read_dataset(&dir.join("inputs"));
    let run_name = scalars
        .get("run_name")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| tags.get("mlflow.runName").cloned())
        .unwrap_or_else(|| mlflow_run_id[..8.min(mlflow_run_id.len())].to_string());
    Ok(ParsedRun {
        dir: dir.to_path_buf(),
        parent: tags.get("mlflow.parentRunId").cloned(),
        mlflow_run_id,
        experiment,
        status: status_name(scalars.get("status").map(String::as_str)),
        start_ms: scalars.get("start_time").and_then(|s| s.parse().ok()),
        end_ms: scalars
            .get("end_time")
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0),
        tags,
        params,
        metrics,
        artifacts,
        dataset,
        run_name,
    })
}

/// Turn the parsed runs into normalized ones, attaching nested runs as attempts.
fn assemble(mut parsed: Vec<ParsedRun>) -> Vec<NormalizedRun> {
    parsed.sort_by(|a, b| a.mlflow_run_id.cmp(&b.mlflow_run_id));
    // parent mlflow id -> [(start time, child mlflow id)], sorted so the attempt index is stable
    let mut children: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for run in &parsed {
        if let Some(parent) = &run.parent {
            children
                .entry(parent.clone())
                .or_default()
                .push((run.start_ms.unwrap_or(0), run.mlflow_run_id.clone()));
        }
    }
    for list in children.values_mut() {
        list.sort();
    }

    let mut out = Vec::with_capacity(parsed.len());
    for run in &parsed {
        let run_id = format!("mlflow:{}", run.mlflow_run_id);
        let fingerprint: Fingerprint = fingerprint::Identity {
            experiment: &run.experiment,
            tags: &run.tags,
            params: &run.params,
            dataset_input: run.dataset.as_deref(),
        }
        .fingerprint();
        let source_ref = run
            .tags
            .get("mlflow.source.name")
            .cloned()
            .unwrap_or_else(|| run.dir.display().to_string());
        let mut record = RunRecord::new(
            run_id.clone(),
            &fingerprint,
            SourceFormat::Mlflow.as_str(),
            &source_ref,
        );
        record.started_at = run.start_ms.map(|ms| (ms.max(0) as u64) / 1000);
        record.finished_at = run.end_ms.map(|ms| (ms.max(0) as u64) / 1000);
        record.status = run.status.clone();
        record.identity = Identity {
            git_head: run.tags.get("mlflow.source.git.commit").cloned(),
            mode: run.tags.get("mlflow.source.type").cloned(),
            ..Identity::default()
        };

        let mut attempts = Vec::new();
        if let Some(list) = children.get(&run.mlflow_run_id) {
            for (index, (_, child_id)) in list.iter().enumerate() {
                let Some(child) = parsed.iter().find(|c| &c.mlflow_run_id == child_id) else {
                    continue;
                };
                let mut attempt = AttemptRecord::new(&run_id, index as u32, &child.run_name);
                attempt.terminal = child.status.clone();
                attempt.reward = last_metric(&child.metrics, "score")
                    .or_else(|| last_metric(&child.metrics, "accuracy"));
                attempt.started_at = child.start_ms.map(|ms| (ms.max(0) as u64) / 1000);
                attempt.finished_at = child.end_ms.map(|ms| (ms.max(0) as u64) / 1000);
                attempt.graded = attempt.reward.is_some();
                attempts.push(attempt);
            }
        }
        record.n_attempts = attempts.len() as u32;
        record.k = run.params.get("k").and_then(|k| k.parse().ok());

        let mut timeline: Vec<u64> = Vec::new();
        if let Some(ms) = run.start_ms {
            timeline.push((ms.max(0) as u64) / 1000);
        }
        for metric in &run.metrics {
            if let Some(ts) = metric.timestamp_ms {
                timeline.push(ts / 1000);
            }
        }
        timeline.sort_unstable();
        timeline.dedup();

        out.push(NormalizedRun {
            run: record,
            attempts,
            shards: Vec::new(),
            artifacts: run.artifacts.clone(),
            metrics: run.metrics.clone(),
            annotations: Vec::new(),
            timeline,
        });
    }
    out
}

/// The last value logged for `name`, by (step, timestamp).
fn last_metric(metrics: &[MetricRecord], name: &str) -> Option<f64> {
    metrics
        .iter()
        .filter(|m| m.name == name)
        .max_by_key(|m| (m.step.unwrap_or(0), m.timestamp_ms.unwrap_or(0)))
        .map(|m| m.value)
}

/// MLflow's numeric status as its name.
fn status_name(status: Option<&str>) -> String {
    match status.unwrap_or("").trim() {
        "1" => "scheduled",
        "2" => "running",
        "3" => "finished",
        "4" => "failed",
        "5" => "killed",
        other if !other.is_empty() => other,
        _ => "unknown",
    }
    .to_string()
}

/// Every `metrics/<key>` file: one record per `timestamp value step` line.
fn read_metrics(dir: &Path, run_id: &str) -> Result<Vec<MetricRecord>, AdapterError> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    for file in files {
        let Some(key) = file.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        let text = std::fs::read_to_string(&file)?;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(timestamp), Some(value)) = (parts.next(), parts.next()) else {
                continue;
            };
            let step = parts
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let (Ok(timestamp), Ok(value)) = (timestamp.parse::<u64>(), value.parse::<f64>())
            else {
                continue;
            };
            let mut metric =
                MetricRecord::new(&format!("mlflow:{run_id}"), RecordKind::Run, &key, value)
                    .with_step(step, Some(timestamp));
            metric.metric_id = format!(
                "mlflow:{run_id}|{key}|{step}|{timestamp}|{}",
                &sha256_hex(value.to_string().as_bytes())[..8]
            );
            out.push(metric);
        }
    }
    Ok(out)
}

/// A `params/` or `tags/` directory: file name is the key, the file body the value.
fn read_flat(dir: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
    let mut out = BTreeMap::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    for file in entries {
        let Some(key) = file.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        let mut value = std::fs::read_to_string(&file)?;
        if value.ends_with('\n') {
            value.pop();
        }
        out.insert(key, value);
    }
    Ok(out)
}

/// Every file under `artifacts/`, its relative path as the role.
fn read_artifacts(dir: &Path, run_id: &str) -> Result<Vec<SourceArtifact>, AdapterError> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&current)?
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path)?;
            let artifact = SourceArtifact::new(&relative, media_type(&relative), bytes)
                .with_owner(format!("mlflow:{run_id}"))
                .with_source_path(relative);
            out.push(artifact);
        }
    }
    Ok(out)
}

/// A dataset digest from MLflow's `inputs/<id>/dataset.json`, if any.
fn read_dataset(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.filter_map(std::result::Result::ok) {
        let file = entry.path().join("dataset.json");
        if !file.is_file() {
            continue;
        }
        let value: serde_json::Value = crate::experiment::source::read_json(&file).ok()?;
        if let Some(digest) = value
            .get("digest")
            .and_then(|d| d.as_str())
            .filter(|d| !d.is_empty())
        {
            return Some(digest.to_string());
        }
    }
    None
}

/// A media type from the file's extension, the same default the record uses otherwise.
fn media_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "json" => "application/json",
        "jsonl" | "ndjson" => "application/x-ndjson",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

/// Parse MLflow's `meta.yaml`: top-level `key: value` scalars and the `tags:` list of key/value.
fn parse_meta(text: &str) -> (BTreeMap<String, String>, Vec<(String, String)>) {
    let mut scalars = BTreeMap::new();
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut in_tags = false;
    let mut tag_key: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if line.starts_with("tags:") {
            in_tags = true;
            continue;
        }
        if in_tags {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("- key:") {
                tag_key = Some(unquote(rest));
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("value:") {
                if let Some(key) = tag_key.take() {
                    tags.push((key, unquote(rest)));
                }
                continue;
            }
            if !line.starts_with([' ', '-']) {
                in_tags = false;
            } else {
                continue;
            }
        }
        if let Some((key, value)) = line.split_once(':') {
            scalars.insert(key.trim().to_string(), unquote(value));
        }
    }
    (scalars, tags)
}

/// Strip YAML's surrounding quotes, and the empty scalar.
fn unquote(value: &str) -> String {
    let value = value.trim();
    let unquoted = if value.len() >= 2
        && ((value.starts_with('\'') && value.ends_with('\''))
            || (value.starts_with('"') && value.ends_with('"')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    };
    unquoted.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("mlflow-adapter-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// The smallest faithful `mlruns` tree: one experiment, one parent run and one nested child.
    fn fixture(root: &Path) {
        let exp = root.join("0");
        std::fs::create_dir_all(&exp).unwrap();
        std::fs::write(exp.join("meta.yaml"), "artifact_location: file:///mlruns/0\ncreation_time: 1700000000000\nexperiment_id: '0'\nlast_update_time: 1700000000000\nlifecycle_stage: active\nname: tiny\n").unwrap();
        let run = exp.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(run.join("params")).unwrap();
        std::fs::create_dir_all(run.join("metrics")).unwrap();
        std::fs::create_dir_all(run.join("tags")).unwrap();
        std::fs::create_dir_all(run.join("artifacts/model")).unwrap();
        std::fs::write(
            run.join("meta.yaml"),
            "artifact_uri: file:///mlruns/0/0123456789abcdef0123456789abcdef/artifacts\nend_time: 1700000005000\nentry_point_name: ''\nexperiment_id: '0'\nlifecycle_stage: active\nrun_id: 0123456789abcdef0123456789abcdef\nrun_name: parent\nsource_name: train.py\nsource_type: 4\nstart_time: 1700000000000\nstatus: 3\nuser_id: clay\ntags:\n- key: mlflow.source.name\n  value: train.py\n- key: model\n  value: fold-ridge\n",
        )
        .unwrap();
        std::fs::write(run.join("params/lr"), "0.1\n").unwrap();
        std::fs::write(run.join("params/epochs"), "3").unwrap();
        std::fs::write(
            run.join("metrics/loss"),
            "1700000001000 0.9 0\n1700000002000 0.5 1\n",
        )
        .unwrap();
        std::fs::write(run.join("tags/dataset"), "sha256:deadbeefdeadbeef").unwrap();
        std::fs::write(run.join("artifacts/model/weights.bin"), b"\x00\x01").unwrap();
        std::fs::write(run.join("artifacts/summary.json"), b"{\"ok\":true}").unwrap();

        let child = exp.join("fedcba9876543210fedcba9876543210");
        std::fs::create_dir_all(child.join("metrics")).unwrap();
        std::fs::write(
            child.join("meta.yaml"),
            "experiment_id: '0'\nlifecycle_stage: active\nrun_id: fedcba9876543210fedcba9876543210\nrun_name: trial-0\nstart_time: 1700000001000\nend_time: 1700000004000\nstatus: 3\ntags:\n- key: mlflow.parentRunId\n  value: 0123456789abcdef0123456789abcdef\n- key: model\n  value: fold-ridge\n",
        )
        .unwrap();
        std::fs::write(child.join("metrics/score"), "1700000004000 0.75 0\n").unwrap();
    }

    fn parent_params() -> BTreeMap<String, String> {
        [
            ("epochs".to_string(), "3".to_string()),
            ("lr".to_string(), "0.1".to_string()),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn a_run_directory_becomes_one_record_with_its_metrics_and_artifacts() {
        let root = scratch("run");
        fixture(&root);
        let runs = MlflowAdapter.absorb(&root).unwrap();
        // The experiment directory holds the parent and the nested child: two normalized runs.
        assert_eq!(runs.len(), 2);
        let parent = runs
            .iter()
            .find(|r| r.run.run_id.starts_with("mlflow:0123"))
            .unwrap();
        assert_eq!(parent.run.suite, "tiny");
        assert_eq!(parent.run.source_format, "mlflow");
        assert_eq!(parent.run.status, "finished");
        assert_eq!(parent.run.started_at, Some(1_700_000_000));
        assert_eq!(parent.run.finished_at, Some(1_700_000_005));
        assert_eq!(
            parent.metrics.iter().filter(|m| m.name == "loss").count(),
            2
        );
        assert_eq!(
            parent
                .metrics
                .iter()
                .find(|m| m.name == "loss" && m.step == Some(1))
                .unwrap()
                .value,
            0.5
        );
        assert_eq!(parent.artifacts.len(), 2);
        assert_eq!(
            parent.attempts.len(),
            1,
            "the nested run is an attempt of the parent"
        );
        assert_eq!(parent.attempts[0].reward, Some(0.75));
        // The parent's fingerprint is the shared derivation, so already_ran can match it.
        assert_eq!(
            parent.run.config_digest,
            fingerprint::config_digest(&parent_params())
        );
    }

    #[test]
    fn a_tampered_or_missing_tree_is_refused_not_silently_empty() {
        let root = scratch("empty");
        let err = MlflowAdapter.absorb(&root).unwrap_err();
        assert!(matches!(err, AdapterError::Shape(_)), "{err}");
    }

    #[test]
    fn the_meta_parser_reads_scalars_and_the_tag_list() {
        let text = "run_id: abc\nstatus: 3\ntags:\n- key: a\n  value: '1'\n- key: b\n  value: two\nsource_name: /x/y.py\n";
        let (scalars, tags) = parse_meta(text);
        assert_eq!(scalars.get("run_id").map(String::as_str), Some("abc"));
        assert_eq!(
            scalars.get("source_name").map(String::as_str),
            Some("/x/y.py")
        );
        assert_eq!(
            tags,
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "two".to_string())
            ]
        );
    }
}

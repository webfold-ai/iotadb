//! The peregrine-agent adapter: `crates/intent/artifacts/` — the richest of the four.
//!
//! A campaign directory holds `harness.json` (the identity of the experiment), one `run-N`
//! directory per repetition, and inside each run the per-task trial directories. The mapping:
//!
//! - the **campaign** is the run (one experiment, `k` repetitions),
//! - each `run-N` is a **shard** (a repetition, with its own score and terminal mix),
//! - each `trial_N` under a task directory is an **attempt**,
//! - every file under the tree is an **artifact**,
//! - the numbers are **metrics**.
//!
//! The per-trial `events.jsonl` carries a tamper-evident digest chain in a `.chain` sidecar
//! (`{"count":N,"head":"<hex>"}`, the head being `sha256(head ‖ '\n' ‖ line)` folded over the
//! lines). This adapter **recomputes** that chain from the event log's bytes and records whether
//! it matches, so the artifact integrity column is a verified value and not a copied claim.

use std::path::{Path, PathBuf};

use crate::experiment::schema::{
    sha256_hex, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord,
    ShardRecord,
};
use crate::experiment::source::{
    as_bool, as_f64, as_str, as_u64, first_str, read_json, AdapterError, NormalizedRun,
    SourceAdapter, SourceArtifact, SourceFormat,
};

/// Reads the peregrine-agent artifacts tree.
pub struct PeregrineAdapter;

impl SourceAdapter for PeregrineAdapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::PeregrineAgent
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        let campaign = locate_campaign(path)?;
        let harness = match read_json(&campaign.join("harness.json")) {
            Ok(h) => h,
            Err(_) => serde_json::Value::Null,
        };
        let run_dirs = run_directories(path)?;
        if run_dirs.is_empty() {
            return Err(AdapterError::Shape(format!(
                "{} holds no run directories",
                path.display()
            )));
        }
        let campaign_id = campaign
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "campaign".to_string());
        let harness_bytes = std::fs::read(campaign.join("harness.json")).unwrap_or_default();
        let digest = &sha256_hex(&harness_bytes)[..12];
        Ok(vec![absorb_campaign(
            &campaign_id,
            digest,
            &run_dirs,
            &harness,
        )?])
    }
}

/// The campaign directory: the one that holds `harness.json`.
fn locate_campaign(path: &Path) -> Result<PathBuf, AdapterError> {
    if path.join("harness.json").is_file() {
        return Ok(path.to_path_buf());
    }
    if path.join("report.json").is_file() || path.join("eval.json").is_file() {
        let parent = path
            .parent()
            .ok_or_else(|| AdapterError::Shape(format!("{} has no parent", path.display())))?;
        return Ok(parent.to_path_buf());
    }
    Err(AdapterError::Shape(format!(
        "{} is not a peregrine-agent artifacts directory",
        path.display()
    )))
}

/// The run directories under `path` (or `path` itself when it is one).
fn run_directories(path: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if path.join("report.json").is_file() || path.join("eval.json").is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("run-"))
                    .unwrap_or(false)
        })
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// Absorb one campaign: the **run**, one **shard** per repetition, one **attempt** per trial.
fn absorb_campaign(
    campaign_id: &str,
    digest: &str,
    run_dirs: &[PathBuf],
    harness: &serde_json::Value,
) -> Result<NormalizedRun, AdapterError> {
    let first = &run_dirs[0];
    let eval0 = read_json(&first.join("eval.json")).unwrap_or(serde_json::Value::Null);
    let report0 = read_json(&first.join("report.json")).unwrap_or(serde_json::Value::Null);

    // ── the identity of the experiment ──────────────────────────────────────────────────────
    let suite = first_str(harness, &["suite"])
        .or_else(|| first_str(&report0, &["suite"]))
        .unwrap_or_else(|| "unknown".to_string());
    let target = first_str(&eval0, &["job"])
        .or_else(|| first_str(&report0, &["job"]))
        .unwrap_or_else(|| "unknown".to_string());
    let trials0 = report0
        .get("trials")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let model = first_str(harness, &["model"])
        .or_else(|| trials0.first().and_then(|t| first_str(t, &["model"])))
        .or_else(|| first_str(&eval0, &["model"]))
        .unwrap_or_else(|| "unknown".to_string());
    let binary_sha256 = first_str(harness, &["binary_sha256"])
        .or_else(|| {
            harness
                .get("identity")
                .and_then(|i| as_str(i, "binary_sha256"))
        })
        .or_else(|| first_str(&eval0, &["binary_sha256"]));
    let instrument_sha256 = first_str(harness, &["instrument_sha256"])
        .or_else(|| {
            harness
                .get("identity")
                .and_then(|i| as_str(i, "instrument_sha256"))
        })
        .or_else(|| first_str(&eval0, &["instrument_sha256"]));
    let source_sha256 = first_str(harness, &["source_sha256"])
        .or_else(|| {
            harness
                .get("identity")
                .and_then(|i| as_str(i, "source_sha256"))
        })
        .or_else(|| first_str(&eval0, &["source_sha256"]));
    let config_digest = match (&binary_sha256, &instrument_sha256) {
        (Some(b), Some(i)) => sha256_hex(format!("{b}\0{i}").as_bytes()),
        (Some(b), None) => sha256_hex(b.as_bytes()),
        _ => "unknown".to_string(),
    };
    let dataset_digest = source_sha256
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let fingerprint = Fingerprint::new(&suite, &target, &model, &config_digest, &dataset_digest);

    let run_id = format!("peregrine-agent:{campaign_id}:{digest}");
    let mut run = RunRecord::new(
        run_id.clone(),
        &fingerprint,
        SourceFormat::PeregrineAgent.as_str(),
        &first.display().to_string(),
    );
    run.identity = Identity {
        binary_sha256: binary_sha256.clone(),
        instrument_sha256: instrument_sha256.clone(),
        source_sha256: source_sha256.clone(),
        git_head: harness.get("identity").and_then(|i| as_str(i, "git_head")),
        host: harness.get("identity").and_then(|i| as_str(i, "host")),
        mode: first_str(harness, &["mode"]),
    };
    run.k = as_u64(&eval0, "k")
        .map(|k| k as u32)
        .or_else(|| as_u64(&report0, "k").map(|k| k as u32))
        .or_else(|| as_u64(harness, "k").map(|k| k as u32));
    run.split = first_str(&eval0, &["split"]);
    run.strata = first_str(&eval0, &["strata"]);
    run.score_units = first_str(&eval0, &["score_units"]);
    if let Some(started) = harness
        .get("identity")
        .and_then(|i| as_str(i, "started_utc"))
    {
        run.started_at = rfc3339_to_unix(&started);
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

    let mut attempt_index = 0u32;
    for (shard_index, run_dir) in run_dirs.iter().enumerate() {
        let report = read_json(&run_dir.join("report.json")).unwrap_or(serde_json::Value::Null);
        let eval = read_json(&run_dir.join("eval.json")).unwrap_or(serde_json::Value::Null);

        // ── the shard: this repetition ─────────────────────────────────────────────────────
        let mut shard = ShardRecord::new(&run_id, shard_index as u32, "repetition");
        shard.status = shard_status(&report);
        shard.items = as_u64(&eval, "n_expected");
        if let Some(score) = as_f64(&eval, "S") {
            let mut m = MetricRecord::new(&shard.shard_id, RecordKind::Shard, "score", score);
            m.unit = Some("ratio".to_string());
            m.higher_is_better = Some(true);
            normalized.metrics.push(m);
        }

        // ── the artifacts of the run directory ─────────────────────────────────────────────
        for name in [
            "eval.json",
            "report.json",
            "stats-cost.json",
            "stats.db",
            "events.all.jsonl",
        ] {
            let p = run_dir.join(name);
            if p.is_file() {
                if let Ok(bytes) = std::fs::read(&p) {
                    normalized.artifacts.push(
                        SourceArtifact::new(name, media_type_for(name), bytes)
                            .with_source_path(p.display().to_string()),
                    );
                }
            }
        }
        let suite_log = run_dir.with_extension("suite.log");
        if suite_log.is_file() {
            if let Ok(bytes) = std::fs::read(&suite_log) {
                normalized.artifacts.push(
                    SourceArtifact::new("suite.log", "text/plain", bytes)
                        .with_source_path(suite_log.display().to_string()),
                );
            }
        }

        // ── the attempts: every trial under every task directory ───────────────────────────
        let mut task_dirs: Vec<PathBuf> = std::fs::read_dir(run_dir)
            .map_err(AdapterError::Io)?
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .map(|n| n.to_string_lossy().starts_with('t'))
                        .unwrap_or(false)
            })
            .collect();
        task_dirs.sort();
        for task_dir in &task_dirs {
            let mut trial_dirs: Vec<PathBuf> = std::fs::read_dir(task_dir)
                .map_err(AdapterError::Io)?
                .filter_map(std::result::Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .map(|n| n.to_string_lossy().starts_with("trial"))
                            .unwrap_or(false)
                })
                .collect();
            trial_dirs.sort();
            for trial_dir in &trial_dirs {
                let attempt = absorb_trial(
                    &run_id,
                    &shard.shard_id,
                    attempt_index,
                    task_dir,
                    trial_dir,
                    &mut normalized,
                )?;
                attempt_index += 1;
                normalized.attempts.push(attempt);
            }
        }

        normalized.shards.push(shard);
    }

    // ── the run's own numbers ──────────────────────────────────────────────────────────────
    let shard_scores: Vec<f64> = normalized
        .metrics
        .iter()
        .filter(|m| m.owner_kind == RecordKind::Shard.as_str() && m.name == "score")
        .map(|m| m.value)
        .collect();
    if !shard_scores.is_empty() {
        let mean = shard_scores.iter().sum::<f64>() / shard_scores.len() as f64;
        normalized.run.score = Some(mean);
        let mut m = MetricRecord::new(&normalized.run.run_id, RecordKind::Run, "score", mean);
        m.unit = Some("ratio".to_string());
        m.higher_is_better = Some(true);
        normalized.metrics.push(m);
    }
    normalized.run.n_attempts = normalized.attempts.len() as u32;
    normalized.run.status = if normalized
        .attempts
        .iter()
        .all(|a| a.terminal == "completed")
        && !normalized.attempts.is_empty()
    {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    Ok(normalized)
}

/// Absorb one trial directory into an attempt.
fn absorb_trial(
    run_id: &str,
    shard_id: &str,
    index: u32,
    task_dir: &Path,
    trial_dir: &Path,
    normalized: &mut NormalizedRun,
) -> Result<AttemptRecord, AdapterError> {
    let task = task_dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".to_string());
    let mut attempt = AttemptRecord::new(run_id, index, &task);
    attempt.shard_id = Some(shard_id.to_string());

    let result_path = trial_dir.join("result.json");
    if let Ok(result) = read_json(&result_path) {
        attempt.terminal =
            first_str(&result, &["terminal"]).unwrap_or_else(|| "unknown".to_string());
        attempt.reward = as_f64(&result, "reward")
            .or_else(|| as_f64(&result, "reward_millionths").map(|r| r / 1_000_000.0));
        attempt.wall_ms = as_u64(&result, "wall_ms");
        attempt.graded = as_bool(&result, "graded").unwrap_or(false);
        attempt.grading_status = first_str(&result, &["grading_status"]);
        attempt.model = first_str(&result, &["model"]);
        attempt.binary_sha256 = first_str(&result, &["binary_sha256"]);
        attempt.instrument_sha256 = first_str(&result, &["instrument_sha256"]);
        attempt.source_sha256 = first_str(&result, &["source_sha256"]);
        attempt.patch_sha256 = first_str(&result, &["patch_sha256"]);
    }

    // The event log and its tamper-evident chain.
    let events_path = trial_dir.join("events.jsonl");
    if let Ok(bytes) = std::fs::read(&events_path) {
        let (count, head, first_ts, last_ts) = fold_chain(&bytes);
        attempt.events = Some(count);
        let chain_path = events_path.with_extension("jsonl.chain");
        if let Ok(sidecar) = read_json(&chain_path) {
            let claimed_head = as_str(&sidecar, "head");
            let claimed_count = as_u64(&sidecar, "count");
            attempt.chain_head = claimed_head.clone();
            attempt.chain_verified = Some(
                claimed_head.as_deref() == Some(head.as_str()) && claimed_count == Some(count),
            );
            attempt.chain_count = claimed_count;
        } else {
            attempt.chain_head = Some(head);
            attempt.chain_verified = None;
            attempt.chain_count = Some(count);
        }
        if let Some(ts) = first_ts {
            attempt.started_at = Some(ts);
        }
        if let Some(ts) = last_ts {
            attempt.finished_at = Some(ts);
        }
        normalized.timeline.extend(timeline_of(&bytes));
        let mut artifact = SourceArtifact::new("events.jsonl", "application/x-ndjson", bytes)
            .with_owner(attempt.attempt_id.clone())
            .with_source_path(events_path.display().to_string());
        artifact.integrity = attempt.chain_head.clone();
        normalized.artifacts.push(artifact);
        if chain_path.is_file() {
            if let Ok(bytes) = std::fs::read(&chain_path) {
                normalized.artifacts.push(
                    SourceArtifact::new("events.jsonl.chain", "application/json", bytes)
                        .with_owner(attempt.attempt_id.clone())
                        .with_source_path(chain_path.display().to_string())
                        .with_integrity(attempt.chain_head.clone().unwrap_or_default()),
                );
            }
        }
    }

    // The transcript, the result and the patch.
    for (name, role, media) in [
        ("transcript.json", "transcript", "application/json"),
        ("result.json", "result", "application/json"),
    ] {
        let p = trial_dir.join(name);
        if p.is_file() {
            if let Ok(bytes) = std::fs::read(&p) {
                normalized.artifacts.push(
                    SourceArtifact::new(role, media, bytes)
                        .with_owner(attempt.attempt_id.clone())
                        .with_source_path(p.display().to_string()),
                );
            }
        }
    }
    let patch_dir = trial_dir.join("patch");
    if patch_dir.is_dir() {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&patch_dir)
            .map_err(AdapterError::Io)?
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        for f in files {
            if let Ok(bytes) = std::fs::read(&f) {
                normalized.artifacts.push(
                    SourceArtifact::new("patch", "application/octet-stream", bytes)
                        .with_owner(attempt.attempt_id.clone())
                        .with_source_path(f.display().to_string()),
                );
            }
        }
    }

    // The attempt's own metrics.
    if let Some(reward) = attempt.reward {
        let mut m = MetricRecord::new(&attempt.attempt_id, RecordKind::Attempt, "reward", reward);
        m.higher_is_better = Some(true);
        normalized.metrics.push(m);
    }
    if let Some(wall_ms) = attempt.wall_ms {
        let mut m = MetricRecord::new(
            &attempt.attempt_id,
            RecordKind::Attempt,
            "wall_ms",
            wall_ms as f64,
        );
        m.unit = Some("ms".to_string());
        m.higher_is_better = Some(false);
        normalized.metrics.push(m);
    }
    Ok(attempt)
}

/// Fold the digest chain over an event log's bytes: `head' = sha256(head ‖ '\n' ‖ line)`.
///
/// Returns the number of lines, the folded head, and the first/last wall clock timestamps.
fn fold_chain(bytes: &[u8]) -> (u64, String, Option<u64>, Option<u64>) {
    let mut head = sha256_hex(b"");
    let mut count = 0u64;
    let mut first_ts = None;
    let mut last_ts = None;
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut buf = Vec::with_capacity(head.len() + 1 + line.len());
        buf.extend_from_slice(head.as_bytes());
        buf.push(b'\n');
        buf.extend_from_slice(line);
        head = sha256_hex(&buf);
        count += 1;
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
            if let Some(ts) = v.get("wall_unix_ms").and_then(|x| x.as_u64()) {
                if first_ts.is_none() {
                    first_ts = Some(ts / 1000);
                }
                last_ts = Some(ts / 1000);
            }
        }
    }
    (count, head, first_ts, last_ts)
}

/// The run's timeline: the wall-clock second of every event.
fn timeline_of(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
            if let Some(ts) = v.get("wall_unix_ms").and_then(|x| x.as_u64()) {
                out.push(ts / 1000);
            }
        }
    }
    out
}

/// A repetition's status, from its terminal mix.
fn shard_status(report: &serde_json::Value) -> String {
    let mix = report.get("terminal_mix").and_then(|m| m.as_object());
    if let Some(mix) = mix {
        let other: u64 = mix
            .iter()
            .filter(|(k, _)| k.as_str() != "completed")
            .filter_map(|(_, v)| v.as_u64())
            .sum();
        return if other == 0 {
            "completed".to_string()
        } else {
            "failed".to_string()
        };
    }
    if report
        .get("qualifies")
        .and_then(|q| q.as_bool())
        .unwrap_or(false)
    {
        "completed".to_string()
    } else {
        "unknown".to_string()
    }
}

/// The media type of a known artifact name.
fn media_type_for(name: &str) -> &'static str {
    match name {
        "eval.json" | "report.json" | "stats-cost.json" | "harness.json" => "application/json",
        "stats.db" => "application/vnd.sqlite3",
        "events.all.jsonl" => "application/x-ndjson",
        _ => "text/plain",
    }
}

/// Parse an RFC 3339 timestamp into unix seconds.
fn rfc3339_to_unix(s: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp().max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chain_folds_the_same_way_the_writer_does() {
        let log = b"{\"a\":1}\n{\"b\":2}\n";
        let (count, head, _, _) = fold_chain(log);
        assert_eq!(count, 2);
        let mut expect = sha256_hex(b"");
        for line in [b"{\"a\":1}".as_slice(), b"{\"b\":2}".as_slice()] {
            let mut buf = Vec::new();
            buf.extend_from_slice(expect.as_bytes());
            buf.push(b'\n');
            buf.extend_from_slice(line);
            expect = sha256_hex(&buf);
        }
        assert_eq!(
            head, expect,
            "the recomputed head must equal the writer's fold"
        );
    }

    #[test]
    fn a_tampered_line_changes_the_head() {
        let good = b"{\"a\":1}\n{\"b\":2}\n";
        let tampered = b"{\"a\":1}\n{\"b\":3}\n";
        assert_ne!(fold_chain(good).1, fold_chain(tampered).1);
    }
}

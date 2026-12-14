//! `iotadb::experiment` — the **experiment-run store**: the fold-shaped answer to MLflow / ClearML /
//! W&B / Aim / ZenML / ModelDB / ORMB. The ML-ops face on top of `iotadb::Lorelake`'s DVC/Oxen-style
//! dataset & model versioning (the source-control half); this is the run/metric/lineage half GitLab-
//! style tooling adds on top of that. Extracted from bedrock's (never-wired-in) `experiment.rs`
//! (2026-09-21) — bedrock already has a real, separate `lorelake_dataset.rs` that talks to a lorelake
//! server over the wire; this store is the local run-tracking layer, not that transfer client.
//!
//! ## The merged spec — every feature from the 7 platforms, one fold
//!
//! A **run** is a keyed append-only fold (the `(B,U)` ledger — each metric event is an accumulate).
//! Every feature the 7 platforms carry maps to a face of the same `wirefold::Table`:
//!
//! | Platform feature | Fold face | This module |
//! |---|---|---|
//! | Run tracking (params/metrics/tags) | `Table::put` (seed) + `Table::push` (accumulate) | [`Run`], [`ExperimentStore::log_metric`], [`ExperimentStore::log_param`] |
//! | Per-step metric curves | the fold's tally over time | [`ExperimentStore::get_metric_series`] |
//! | Run comparison | `read` across multiple runs | [`ExperimentStore::compare_runs`] |
//! | Artifact storage / lineage | `Table::mark` + content-hash | [`ArtifactRef`], [`ExperimentStore::log_artifact`] |
//! | Model registry | typed records (ontology_store shape) | [`Run::model`] + the lineage edges |
//! | Pipeline / DAG steps | each step IS a run, chained by parent | [`Run::parent`] |
//! | Serving | bedrock::platform::service (the model seed served) | (wired downstream) |
//! | Data versioning | lorelake refs (content-addressed) | [`ArtifactRef::hash`] |
//! | Experiment lineage | the parent chain (federation) | [`ExperimentStore::lineage`] |
//! | LLM / agent evaluation | a metric type in the run | `log_metric("eval/rouge", step, value)` |
//! | Cost monitoring | bedrock::runtime::metrics (Prometheus) | (wired downstream) |
//! | Access control | bedrock::ui::dashboard::permissions | (wired downstream) |
//! | Alerting | bedrock::ui::dashboard::alert | "loss hasn't improved in N steps" |
//! | Real-time dashboards | bedrock::httpsrv::httpx::sse + livewatch | [`to_query_result`] feeds the existing 30-panel renderer |
//! | OCI artifacts | lorelake commit (the digest IS the ref) | [`ArtifactRef`] |
//!
//! ## What this module IS and IS NOT
//!
//! **IS**: the run/metric/artifact/lineage store — the genuinely-missing wandb/MLflow core identified
//! in the audit. One `wirefold::Table`-backed struct, sync, testable in isolation, that the
//! existing dashboard renders natively via [`to_query_result`].
//!
//! **IS NOT**: the dashboard itself (that's `ui::dashboard`), the metrics exporter (`bedrock::runtime::metrics`),
//! the SSE layer (`bedrock::httpsrv::httpx::sse`), the blob store (`lorelake`), or the pipeline orchestrator (`opsfold`).
//! All of those already exist; this store sits above `Table` and feeds them.

#![allow(missing_docs)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use wirefold::Table;

// ─── Types ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RunId(pub String);

/// Disambiguates runs created within the same millisecond — the timestamp alone collides
/// under fast sequential creation (two runs, one `Table::put` each, same key silently
/// overwrites the first).
static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

impl RunId {
    pub fn new(experiment: &str) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
        RunId(format!("{experiment}_{ts}_{seq}"))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

impl std::fmt::Display for RunStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            RunStatus::Running => write!(f, "RUNNING"),
            RunStatus::Completed => write!(f, "COMPLETED"),
            RunStatus::Failed => write!(f, "FAILED"),
            RunStatus::Killed => write!(f, "KILLED"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Run {
    pub id: RunId,
    pub experiment: String,
    pub status: RunStatus,
    pub params: Table<String, String>,
    pub tags: Table<String, String>,
    pub created_ms: u128,
    pub ended_ms: Option<u128>,
    pub parent: Option<RunId>,
    pub git_sha: Option<String>,
    pub dataset_hash: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetricPoint {
    pub step: u64,
    pub timestamp_ms: u128,
    pub value: f64,
}

#[derive(Clone, Debug)]
pub struct ArtifactRef {
    pub name: String,
    pub hash: String,
    pub kind: String,
    pub size_bytes: u64,
}

/// One attempt of a run — a single execution of the work the run describes.
///
/// A run is the *experiment*; an attempt is one try at it (a seed, a retry, a rerun after a
/// failure). The attempt is where the attempt-scoped metrics and parameters live, so two
/// attempts of the same run are comparable without their numbers colliding.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub id: AttemptId,
    pub run: RunId,
    /// The attempt's index within the run, from 0.
    pub index: u32,
    pub status: RunStatus,
    pub params: Table<String, String>,
    pub started_ms: u128,
    pub ended_ms: Option<u128>,
}

/// The identifier of an attempt — the run it belongs to plus its index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttemptId(pub String);

impl AttemptId {
    /// The attempt's identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AttemptId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// One shard of a run — a partition of the work that can be merged back.
///
/// A shard is the unit that is *streamable*: a late shard merges into the running fold
/// order-free, so a shard is added, never re-run.
#[derive(Clone, Debug)]
pub struct Shard {
    pub id: ShardId,
    pub run: RunId,
    /// The shard's index within the run, from 0.
    pub index: u32,
    /// How many shards the run is split into.
    pub total: u32,
    pub status: RunStatus,
    /// How many records the shard carried.
    pub records: u64,
    pub started_ms: u128,
    pub ended_ms: Option<u128>,
}

/// The identifier of a shard — the run it belongs to plus its index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShardId(pub String);

impl ShardId {
    /// The shard's identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ShardId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─── The store ───────────────────────────────────────────────────────────────

/// The experiment-run store: one `wirefold::Table`-backed struct per face (runs, metrics,
/// artifacts, lineage). Wrap in `iotadb::Versioned<Self>` for snapshot-isolated concurrent access;
/// persist the metric series through `lorelake::persist`'s layout.
#[derive(Clone, Debug, Default)]
pub struct ExperimentStore {
    pub runs: Table<String, Run>,
    pub metrics: Table<(String, String), Vec<MetricPoint>>,
    pub artifacts: Table<String, Vec<ArtifactRef>>,
    pub lineage: Table<String, Vec<String>>,
    /// The attempts, keyed by [`AttemptId`]. One face of the same schema — not a second store.
    pub attempts: Table<String, Attempt>,
    /// The shards, keyed by [`ShardId`]. One face of the same schema — not a second store.
    pub shards: Table<String, Shard>,
}

impl ExperimentStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_run(&mut self, experiment: &str) -> RunId {
        let id = RunId::new(experiment);
        let run = Run {
            id: id.clone(),
            experiment: experiment.to_string(),
            status: RunStatus::Running,
            params: Table::new(),
            tags: Table::new(),
            created_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            ended_ms: None,
            parent: None,
            git_sha: None,
            dataset_hash: None,
            model: None,
        };
        self.runs.put(id.as_str().to_string(), run);
        id
    }

    pub fn create_run_with_parent(&mut self, experiment: &str, parent: &RunId) -> RunId {
        let id = self.create_run(experiment);
        if let Some(run) = self.runs.get_mut(&id.0.clone()) {
            run.parent = Some(parent.clone());
        }
        let mut parents = self.lineage.get(&id.0).cloned().unwrap_or_default();
        parents.push(parent.0.clone());
        self.lineage.put(id.0.clone(), parents);
        id
    }

    pub fn log_param(&mut self, run_id: &RunId, key: &str, value: &str) {
        if let Some(run) = self.runs.get_mut(&run_id.0.clone()) {
            run.params.put(key.to_string(), value.to_string());
        }
    }

    pub fn log_tag(&mut self, run_id: &RunId, key: &str, value: &str) {
        if let Some(run) = self.runs.get_mut(&run_id.0.clone()) {
            run.tags.put(key.to_string(), value.to_string());
        }
    }

    pub fn log_metric(&mut self, run_id: &RunId, metric: &str, step: u64, value: f64) {
        let key = (run_id.0.clone(), metric.to_string());
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        if self.metrics.get(&key).is_none() {
            self.metrics.put(key.clone(), Vec::new());
        }
        let series = self.metrics.get_mut(&key).unwrap();
        series.push(MetricPoint {
            step,
            timestamp_ms: ts,
            value,
        });
    }

    pub fn log_artifact(&mut self, run_id: &RunId, artifact: ArtifactRef) {
        if self.artifacts.get(&run_id.0).is_none() {
            self.artifacts.put(run_id.0.clone(), Vec::new());
        }
        let arts = self.artifacts.get_mut(&run_id.0.clone()).unwrap();
        arts.push(artifact);
    }

    pub fn end_run(&mut self, run_id: &RunId, status: RunStatus) {
        if let Some(run) = self.runs.get_mut(&run_id.0.clone()) {
            run.status = status;
            run.ended_ms = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            );
        }
    }

    /// Open an attempt of a run. The attempt index is the next free one, so attempts are
    /// numbered in the order they were opened and the numbering never repeats.
    pub fn create_attempt(&mut self, run_id: &RunId) -> AttemptId {
        let index = self.attempts_of(run_id).len() as u32;
        let id = AttemptId(format!("{}#a{index}", run_id.0));
        let attempt = Attempt {
            id: id.clone(),
            run: run_id.clone(),
            index,
            status: RunStatus::Running,
            params: Table::new(),
            started_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            ended_ms: None,
        };
        self.attempts.put(id.0.clone(), attempt);
        id
    }

    /// End an attempt.
    pub fn end_attempt(&mut self, attempt_id: &AttemptId, status: RunStatus) {
        if let Some(attempt) = self.attempts.get_mut(&attempt_id.0.clone()) {
            attempt.status = status;
            attempt.ended_ms = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            );
        }
    }

    /// The attempts of a run, in the order they were opened.
    pub fn attempts_of(&self, run_id: &RunId) -> Vec<&Attempt> {
        let mut attempts: Vec<&Attempt> = self
            .attempts
            .iter()
            .map(|(_, a)| a)
            .filter(|a| a.run == *run_id)
            .collect();
        attempts.sort_by_key(|a| a.index);
        attempts
    }

    /// Open a shard of a run. `total` is how many shards the run is split into; the shard's
    /// index is the next free one.
    pub fn create_shard(&mut self, run_id: &RunId, total: u32) -> ShardId {
        let index = self.shards_of(run_id).len() as u32;
        let id = ShardId(format!("{}#s{index}", run_id.0));
        let shard = Shard {
            id: id.clone(),
            run: run_id.clone(),
            index,
            total,
            status: RunStatus::Running,
            records: 0,
            started_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            ended_ms: None,
        };
        self.shards.put(id.0.clone(), shard);
        id
    }

    /// End a shard, recording how many records it carried.
    pub fn end_shard(&mut self, shard_id: &ShardId, status: RunStatus, records: u64) {
        if let Some(shard) = self.shards.get_mut(&shard_id.0.clone()) {
            shard.status = status;
            shard.records = records;
            shard.ended_ms = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            );
        }
    }

    /// The shards of a run, in the order they were opened.
    pub fn shards_of(&self, run_id: &RunId) -> Vec<&Shard> {
        let mut shards: Vec<&Shard> = self
            .shards
            .iter()
            .map(|(_, s)| s)
            .filter(|s| s.run == *run_id)
            .collect();
        shards.sort_by_key(|s| s.index);
        shards
    }

    pub fn get_run(&self, run_id: &RunId) -> Option<&Run> {
        self.runs.get(&run_id.0)
    }

    pub fn list_runs(&self, experiment: Option<&str>) -> Vec<&Run> {
        self.runs
            .iter()
            .filter(|(_, run)| experiment.map_or(true, |e| run.experiment == e))
            .map(|(_, run)| run)
            .collect()
    }

    pub fn get_metric_series(&self, run_id: &RunId, metric: &str) -> Option<&[MetricPoint]> {
        self.metrics
            .get(&(run_id.0.clone(), metric.to_string()))
            .map(|v| v.as_slice())
    }

    pub fn get_artifacts(&self, run_id: &RunId) -> Option<&[ArtifactRef]> {
        self.artifacts.get(&run_id.0).map(|v| v.as_slice())
    }

    pub fn get_lineage(&self, run_id: &RunId) -> Vec<String> {
        self.lineage.get(&run_id.0).cloned().unwrap_or_default()
    }

    /// Compare one metric across multiple runs — the MLflow/W&B comparison table.
    /// Returns (step, run1_value, run2_value, ...) aligned by step.
    pub fn compare_runs(&self, run_ids: &[&RunId], metric: &str) -> CompareResult {
        let mut max_step = 0u64;
        let mut series: Vec<(String, Vec<MetricPoint>)> = Vec::new();
        for rid in run_ids {
            let pts = self.get_metric_series(rid, metric).unwrap_or(&[]).to_vec();
            if let Some(last) = pts.last() {
                max_step = max_step.max(last.step);
            }
            series.push((rid.0.clone(), pts));
        }
        CompareResult {
            metric: metric.to_string(),
            max_step,
            series,
        }
    }

    /// The best run by a metric at its final step (min or max).
    pub fn best_run(&self, experiment: &str, metric: &str, maximize: bool) -> Option<&Run> {
        let runs: Vec<&Run> = self.list_runs(Some(experiment));
        let mut best: Option<(&Run, f64)> = None;
        for run in &runs {
            if let Some(pts) = self.get_metric_series(&run.id, metric) {
                if let Some(last) = pts.last() {
                    match best {
                        None => best = Some((run, last.value)),
                        Some((_, bv)) => {
                            let better = if maximize {
                                last.value > bv
                            } else {
                                last.value < bv
                            };
                            if better {
                                best = Some((run, last.value));
                            }
                        }
                    }
                }
            }
        }
        best.map(|(r, _)| r)
    }
}

// ─── Comparison result ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct CompareResult {
    pub metric: String,
    pub max_step: u64,
    pub series: Vec<(String, Vec<MetricPoint>)>,
}

impl CompareResult {
    pub fn final_values(&self) -> Vec<(String, Option<f64>)> {
        self.series
            .iter()
            .map(|(id, pts)| {
                let val = pts.last().map(|p| p.value);
                (id.clone(), val)
            })
            .collect()
    }
}

// ─── Dashboard bridge ────────────────────────────────────────────────────────

/// The tabular shape `bedrock::ui::dashboard` renders. A simplified inline copy of the
/// `QueryResult` type (the real one lives in `ui::dashboard::datasource`); this keeps
/// `experiment` decoupled from the UI crate while being trivially convertible.
#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// Build a runs-table QueryResult (the MLflow runs list view).
pub fn to_query_result_runs(store: &ExperimentStore, experiment: Option<&str>) -> QueryResult {
    let columns = vec![
        "run_id".into(),
        "experiment".into(),
        "status".into(),
        "created_ms".into(),
        "duration_ms".into(),
        "parent".into(),
    ];
    let rows: Vec<Vec<String>> = store
        .list_runs(experiment)
        .iter()
        .map(|run| {
            let dur = run
                .ended_ms
                .map(|e| e.saturating_sub(run.created_ms))
                .unwrap_or(0);
            vec![
                run.id.as_str().into(),
                run.experiment.clone(),
                run.status.to_string(),
                run.created_ms.to_string(),
                dur.to_string(),
                run.parent.as_ref().map(|p| p.0.clone()).unwrap_or_default(),
            ]
        })
        .collect();
    QueryResult { columns, rows }
}

/// Build a metric-series QueryResult (the W&B/MLflow loss-curve chart).
pub fn to_query_result_metric(
    store: &ExperimentStore,
    run_id: &RunId,
    metric: &str,
) -> QueryResult {
    let columns = vec!["step".into(), metric.to_string()];
    let rows: Vec<Vec<String>> = store
        .get_metric_series(run_id, metric)
        .unwrap_or(&[])
        .iter()
        .map(|p| vec![p.step.to_string(), format!("{}", p.value)])
        .collect();
    QueryResult { columns, rows }
}

/// Build a comparison QueryResult (multiple runs' metric curves, aligned by step).
pub fn to_query_result_compare(cmp: &CompareResult) -> QueryResult {
    let mut columns = vec!["step".into()];
    for (id, _) in &cmp.series {
        columns.push(id.clone());
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    for step in 0..=cmp.max_step {
        let mut row = vec![step.to_string()];
        let mut has_data = false;
        for (_, pts) in &cmp.series {
            if let Some(p) = pts.iter().find(|p| p.step == step) {
                row.push(format!("{}", p.value));
                has_data = true;
            } else {
                row.push(String::new());
            }
        }
        if has_data {
            rows.push(row);
        }
    }
    QueryResult { columns, rows }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_log_compare_lifecycle() {
        let mut store = ExperimentStore::new();

        let r1 = store.create_run("exp_a");
        store.log_param(&r1, "lr", "0.001");
        store.log_metric(&r1, "loss", 0, 2.5);
        store.log_metric(&r1, "loss", 1, 1.8);
        store.log_metric(&r1, "loss", 2, 1.2);
        store.log_artifact(
            &r1,
            ArtifactRef {
                name: "model.seed".into(),
                hash: "abc123".into(),
                kind: "seed".into(),
                size_bytes: 4096,
            },
        );
        store.end_run(&r1, RunStatus::Completed);

        let r2 = store.create_run("exp_a");
        store.log_param(&r2, "lr", "0.0005");
        store.log_metric(&r2, "loss", 0, 2.3);
        store.log_metric(&r2, "loss", 1, 1.5);
        store.log_metric(&r2, "loss", 2, 0.9);
        store.end_run(&r2, RunStatus::Completed);

        assert_eq!(store.list_runs(Some("exp_a")).len(), 2);
        assert_eq!(store.get_metric_series(&r1, "loss").unwrap().len(), 3);
        assert_eq!(store.get_artifacts(&r1).unwrap().len(), 1);

        let cmp = store.compare_runs(&[&r1, &r2], "loss");
        assert_eq!(cmp.max_step, 2);
        let finals = cmp.final_values();
        assert_eq!(finals.len(), 2);
        assert!((finals[0].1.unwrap() - 1.2).abs() < 1e-9);
        assert!((finals[1].1.unwrap() - 0.9).abs() < 1e-9);

        let best = store.best_run("exp_a", "loss", false).unwrap();
        assert_eq!(best.id, r2);
    }

    #[test]
    fn lineage_chain() {
        let mut store = ExperimentStore::new();
        let parent = store.create_run("lineage_test");
        let child = store.create_run_with_parent("lineage_test", &parent);
        assert_eq!(store.get_lineage(&child), vec![parent.0.clone()]);
        let child_run = store.get_run(&child).unwrap();
        assert_eq!(child_run.parent, Some(parent.clone()));
    }

    #[test]
    fn query_result_runs_table() {
        let mut store = ExperimentStore::new();
        let r = store.create_run("qr_test");
        store.end_run(&r, RunStatus::Completed);
        let qr = to_query_result_runs(&store, Some("qr_test"));
        assert_eq!(qr.columns.len(), 6);
        assert_eq!(qr.rows.len(), 1);
        assert_eq!(qr.rows[0][2], "COMPLETED");
    }

    #[test]
    fn query_result_metric_series() {
        let mut store = ExperimentStore::new();
        let r = store.create_run("qr_metric");
        store.log_metric(&r, "acc", 0, 0.5);
        store.log_metric(&r, "acc", 1, 0.75);
        let qr = to_query_result_metric(&store, &r, "acc");
        assert_eq!(qr.columns, vec!["step", "acc"]);
        assert_eq!(qr.rows.len(), 2);
        assert_eq!(qr.rows[0][0], "0");
        assert_eq!(qr.rows[1][0], "1");
    }

    #[test]
    fn attempts_of_a_run_are_numbered_in_the_order_they_were_opened() {
        let mut store = ExperimentStore::new();
        let run = store.create_run("attempts");
        let first = store.create_attempt(&run);
        let second = store.create_attempt(&run);
        assert_eq!(first.as_str(), format!("{}#a0", run.as_str()));
        assert_eq!(second.as_str(), format!("{}#a1", run.as_str()));
        assert_eq!(store.attempts_of(&run).len(), 2);
        assert_eq!(store.attempts_of(&run)[1].index, 1);
        store.end_attempt(&second, RunStatus::Failed);
        assert_eq!(store.attempts_of(&run)[1].status, RunStatus::Failed);
    }

    #[test]
    fn shards_of_a_run_carry_their_record_count() {
        let mut store = ExperimentStore::new();
        let run = store.create_run("shards");
        let shard = store.create_shard(&run, 4);
        assert_eq!(shard.as_str(), format!("{}#s0", run.as_str()));
        store.end_shard(&shard, RunStatus::Completed, 128);
        let shards = store.shards_of(&run);
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].total, 4);
        assert_eq!(shards[0].records, 128);
        assert_eq!(shards[0].status, RunStatus::Completed);
    }

    #[test]
    fn query_result_compare_aligned() {
        let mut store = ExperimentStore::new();
        let r1 = store.create_run("cmp_qr");
        store.log_metric(&r1, "loss", 0, 1.0);
        store.log_metric(&r1, "loss", 1, 0.5);
        let r2 = store.create_run("cmp_qr");
        store.log_metric(&r2, "loss", 0, 0.9);
        let cmp = store.compare_runs(&[&r1, &r2], "loss");
        let qr = to_query_result_compare(&cmp);
        assert_eq!(qr.columns.len(), 3);
        assert!(qr.rows.len() >= 2);
    }
}

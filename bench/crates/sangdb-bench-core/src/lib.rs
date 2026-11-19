//! `sangdb-bench-core` — shared types and utilities across the bench /
//! eval crates. Keeps the workspace thin: every bench writes a
//! `BenchResult` JSON with the same shape, and an `EvalRun` aggregate is
//! what `scripts/collect.py` emits per CI run.
//!
//! Reproducibility: every result embeds `Manifest { dep_revs, env_hash,
//! start_iso }`. The merge_max_converges theorem underwrites the
//! correctness claim at the CRDT layer; the ontology benches compare
//! against it.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Where the bench was run. Recorded for stack-attribution in results/.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    Native,
    DockerAlpine,
    DockerDebianSlim,
    DockerUbuntu,
    Wsl,
    Other(String),
}

/// What was bench'd. The `Crates` field name is what shows up in CSV
/// columns and result filenames, so keep them short.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    /// Direct sangdb::ontology::conflicts::resolve_by_max — the
    /// `merge_max_converges` primitive.
    OntologyResolveMax,
    /// hashtrinity::Table fold/accumulate (NB face; the bytes-on-disk
    /// index is built in sangdb-bench-store).
    HashtrinityTable,
    /// biota-sheets cell CRDT end-to-end through HTTP.
    BiotaCellCrdtHttp,
    /// raw_sync chunk copy across local sockets.
    RawSyncChunks,
}

/// Deps at bench time, as captured by `scripts/lock-deps.sh`. The
/// `sangdb_rev`, `hashtrinity_rev`, `biota_rev` are git revs; the Rust
/// toolchain is the running `rustc --version` capture.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub host: HostKind,
    pub cpu_count: usize,
    pub mem_bytes: u64,
    pub rustc_version: String,
    pub os: String,
    pub arch: String,
    pub crate_versions: Vec<(String, String)>,
    pub start_iso: String, // RFC 3339
    pub surface: Surface,
    pub commit: Option<String>,
}

/// One measurement — typically one iteration of a Criterion bench.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    pub kind: String,         // "time", "throughput", etc.
    pub value: f64,           // ns (lower-is-better) or op/s (higher)
    pub unit: String,         // "ns", "us", "ops_per_sec", "MB_s"
    pub iteration: Option<usize>, // for non-aggregated samples
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioSpec {
    pub name: String,
    pub n: usize,             // size of the data set (cells, props, etc.)
    pub warmup_ms: u64,
    pub measurement_ms: u64,
    pub notes: Option<String>,
}

/// Aggregate: min, mean, stddev of `values`. Always computed from raw
/// samples so reviewers can audit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub kind: String,
    pub unit: String,
    pub min: f64,
    pub mean: f64,
    pub median: f64,
    pub p95: f64,
    pub p99: f64,
    pub stddev: f64,
    pub n: usize,
    /// True if the CRDT property held: two replicas, given the same
    /// competing entries in any order, converge to the same value.
    pub crdt_property_held: Option<bool>,
}

/// One bench/eval run. `results/<bench>/<date>/<scenario>.json` carries
/// one of these.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchResult {
    pub manifest: Manifest,
    pub scenario: ScenarioSpec,
    pub summary: Summary,
    /// Only meaningful for CRDT correctness: the sequence of
    /// `(episode_id, value)` writes in arrival order across both
    /// replicas. Used by `tests/property.rs` to re-run the merge.
    pub competing_log: Option<Vec<(String, String)>>,
    /// Crate-invariant: every result JSON must round-trip.
    pub schema_version: u32,
}

impl BenchResult {
    pub fn write_to(&self, path: &PathBuf) -> std::io::Result<()> {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(path, serde_json::to_vec_pretty(self).unwrap())
    }
}

/// Generate the `results/<bench>/<date>/<scenario>.json` path for a
/// given run. The date is the host's local date.
pub fn result_path(bench: &str, scenario: &str, start_iso: &str) -> PathBuf {
    let date = start_iso.split('T').next().unwrap_or("undated").to_string();
    PathBuf::from("results")
        .join(bench)
        .join(date)
        .join(format!("{scenario}.json"))
}

/// Capture the current host's manifest. CPU count via std::thread, mem
/// via /proc/meminfo on linux, otherwise both None.
pub fn capture_manifest(surface: Surface, host: HostKind, commit: Option<String>) -> Manifest {
    use std::process::Command;
    let cpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mem = read_mem_bytes();
    let rustc = Command::new("rustc").arg("--version").output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    Manifest {
        host,
        cpu_count: cpu,
        mem_bytes: mem,
        rustc_version: rustc,
        os,
        arch,
        crate_versions: vec![], // filled by scripts/lock-deps.sh, not at runtime
        start_iso: chrono::Utc::now().to_rfc3339(),
        surface,
        commit,
    }
}

fn read_mem_bytes() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()
                    .and_then(|x| x.parse().ok()).unwrap_or(0);
                return kb * 1024;
            }
        }
    }
    0
}

/// Build a `Summary` from raw samples. We always compute stddev via the
/// sample formula (n-1 in the denominator), matching Criterion's choice
/// so a reviewer comparing our JSON to a Criterion HTML report sees the
/// same numbers.
pub fn summarise(samples: &[f64], unit: &str, kind: &str,
                 crdt_held: Option<bool>) -> Summary {
    let n = samples.len();
    let mut sorted: Vec<f64> = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min = sorted.first().copied().unwrap_or(0.0);
    let max = sorted.last().copied().unwrap_or(0.0);
    let mean = samples.iter().sum::<f64>() / n.max(1) as f64;
    let variance = samples.iter()
        .map(|x| (x - mean).powi(2)).sum::<f64>()
        / (n.saturating_sub(1)).max(1) as f64;
    let stddev = variance.sqrt();
    Summary {
        kind: kind.into(),
        unit: unit.into(),
        min, mean,
        median: sorted.get(n / 2).copied().unwrap_or(0.0),
        p95: sorted.get((n * 95) / 100).copied().unwrap_or(max),
        p99: sorted.get((n * 99) / 100).copied().unwrap_or(max),
        stddev,
        n,
        crdt_property_held: crdt_held,
    }
}

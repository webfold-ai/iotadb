//! N200 — WANDR (Perplexity, arxiv 2608.14747): Wide and Deep Research benchmark.
//! 500 hierarchical qualification tasks (company(n) → employee(m) → url(k)).
//! Reference-free, evidence-verified grading per record (page-fetch + validity + excerpt support).
//!
//! Shells to the upstream `wandr` Python tool on the remote.
//!
//! Per-row shape (one row per WANDR run):
//!   {
//!     "wandr_task": str, "commit": str, "branch": str, "timestamp": str,
//!     "soft_f1": float, "hard_f1": float, "soft_precision": float, "soft_recall": float,
//!     "discovery": float, "enrichment": float, "extraction": float, "evidence": float,
//!     "records_submitted": int, "n_records_required": int
//!   }
//!
//! Build / run:
//!     cargo build -p memoryfold --bin wandr
//!     wandr --wandr-repo ./agent-bench-repos/wandr \
//!           --task abm_provider_commercial_provenance \
//!           --runs-dir ./wandr-runs/ \
//!           --binary wandr-abm --limit 1

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::process::Command;
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    runs: usize,
    soft_f1_sum: f64,
    hard_f1_sum: f64,
    soft_p_sum: f64,
    soft_r_sum: f64,
    discovery_sum: f64,
    enrichment_sum: f64,
    extraction_sum: f64,
    records_submitted_sum: u64,
    records_required_sum: u64,
}

fn main() {
    let wandr_repo =
        arg_value("--wandr-repo").unwrap_or_else(|| "./agent-bench-repos/wandr".to_string());
    let task =
        arg_value("--task").unwrap_or_else(|| "abm_provider_commercial_provenance".to_string());
    let runs_dir = arg_value("--runs-dir").unwrap_or_else(|| "./wandr-runs".to_string());
    let binary = arg_value("--binary").unwrap_or_else(|| "wandr-adapter".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics::default();

    let mut cmd = Command::new("uv");
    cmd.args([
        "run",
        "--project",
        "./agent-bench-repos/search_evals",
        "python",
        "-m",
        "search_evals",
        "run",
        "--system",
        "wandr",
        "--suite",
        "wandr",
        "--task",
        &task,
        "--binary",
        &binary,
        "--runs-dir",
        &runs_dir,
    ]);
    if let Ok(n) = env::var("PERPLEXITY_API_KEY") {
        cmd.env("PERPLEXITY_API_KEY", n);
    }
    if let Ok(n) = env::var("OPENAI_API_KEY") {
        cmd.env("OPENAI_API_KEY", n);
    }
    if limit > 0 {
        cmd.args(["--limit", &limit.to_string()]);
    }

    if dry_run {
        let spec = format!(
            "wandr --wandr-repo {} --task {} --binary {} --runs-dir {} --limit {}",
            wandr_repo, task, binary, runs_dir, limit
        );
        println!("dataset=wandr");
        println!("implementation=memoryfold streaming binary; Perplexity WANDR benchmark");
        println!("mode=dry-run");
        println!("command={spec}");
        println!("elapsed_s={:.3}", started.elapsed().as_secs_f64());
        return;
    }

    let output = cmd.output();
    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            parse_wandr_output(&stdout, &stderr, &mut m);
        }
        Err(e) => eprintln!("wandr invocation failed: {e}"),
    }

    let elapsed = started.elapsed().as_secs_f64();
    let runs = m.runs.max(1) as f64;
    println!("dataset={wandr_repo}/{task}");
    println!("bench=N200 wandr");
    println!("implementation=memoryfold streaming binary; WANDR Perplexity wide-deep research");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("runs={}", m.runs);
    println!("mean_soft_f1={:.6}", m.soft_f1_sum / runs);
    println!("mean_hard_f1={:.6}", m.hard_f1_sum / runs);
    println!("mean_soft_precision={:.6}", m.soft_p_sum / runs);
    println!("mean_soft_recall={:.6}", m.soft_r_sum / runs);
    println!("mean_discovery={:.6}", m.discovery_sum / runs);
    println!("mean_enrichment={:.6}", m.enrichment_sum / runs);
    println!("mean_extraction={:.6}", m.extraction_sum / runs);
    println!(
        "records_submitted={} records_required={}",
        m.records_submitted_sum, m.records_required_sum
    );
    println!("published_baseline_source=arXiv 2608.14747 (WANDR Perplexity)");
    println!("published_baseline=0.363 soft_f1 / 0.133 hard_f1 (Search as Code)");
    println!("elapsed_s={:.3}", elapsed);
}

fn parse_wandr_output(stdout: &str, stderr: &str, m: &mut Metrics) {
    // WANDR's verifier writes wandr_metrics.json per trial; read most recent
    for line in stdout.lines().chain(stderr.lines()) {
        if line.starts_with('{') && line.contains("soft_f1") {
            if let Ok(v) = parse_json::<Value>(line) {
                accumulate(m, &v);
            }
        }
    }
    // Fallback to scanning result files if stdout doesn't have JSON
    let metric_files = ["wandr_metrics.json", "result.json"];
    for f in metric_files {
        if let Ok(s) = std::fs::read_to_string(format!("./wandr-runs/{f}")) {
            if let Ok(v) = parse_json::<Value>(&s) {
                accumulate(m, &v);
                m.runs += 1;
            }
        }
    }
}

fn accumulate(m: &mut Metrics, v: &Value) {
    let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let i = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    m.soft_f1_sum += f("soft_f1");
    m.hard_f1_sum += f("hard_f1");
    m.soft_p_sum += f("precision_by_row");
    m.soft_r_sum += f("recall_by_row");
    m.discovery_sum += f("discovery");
    m.enrichment_sum += f("enrichment");
    m.extraction_sum += f("extraction");
    m.records_submitted_sum += i("records_submitted");
    m.records_required_sum += i("n_records_required");
    m.runs += 1;
}

fn arg_value(flag: &str) -> Option<String> {
    env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

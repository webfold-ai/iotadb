//! N201 — DRACO (Perplexity, arxiv 2602.11685): Deep Research Accuracy, Completeness,
//! and Objectivity benchmark. Cross-domain tasks across 10 domains, 40 countries.
//! 4 grading dimensions: factual accuracy, completeness/presentation, objectivity, citation.
//!
//! Shells to the upstream DRACO Python tool on the remote (HF dataset perplexity-ai/draco).
//!
//! Per-row shape (one row per DRACO run):
//!   {
//!     "draco_task": str, "domain": str, "country": str,
//!     "accuracy": float, "completeness": float, "objectivity": float, "citation": float,
//!     "overall": float
//!   }
//!
//! Build / run:
//!     cargo build -p memoryfold --bin draco
//!     draco --draco-repo ./agent-bench-repos/draco --task <name> --limit 1

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::env;
use std::process::Command;
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    runs: usize,
    accuracy_sum: f64,
    completeness_sum: f64,
    objectivity_sum: f64,
    citation_sum: f64,
    overall_sum: f64,
}

fn main() {
    let draco_repo =
        arg_value("--draco-repo").unwrap_or_else(|| "./agent-bench-repos/draco".to_string());
    let task = arg_value("--task").unwrap_or_default();
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics::default();

    if dry_run {
        println!("dataset={draco_repo}/{task}");
        println!("bench=N201 draco");
        println!("implementation=memoryfold streaming binary; DRACO Perplexity deep research");
        println!("mode=dry-run");
        println!("command=uv run python -m draco.run --task {task} --limit {limit}");
        println!("elapsed_s={:.3}", started.elapsed().as_secs_f64());
        return;
    }

    // Run DRACO via its Python entrypoint; pull metrics from output
    let mut cmd = Command::new("uv");
    cmd.args([
        "run",
        "--project",
        &draco_repo,
        "python",
        "-m",
        "draco.run",
        "--task",
        &task,
    ]);
    if limit > 0 {
        cmd.args(["--limit", &limit.to_string()]);
    }
    if let Ok(k) = env::var("PERPLEXITY_API_KEY") {
        cmd.env("PERPLEXITY_API_KEY", k);
    }
    if let Ok(k) = env::var("OPENAI_API_KEY") {
        cmd.env("OPENAI_API_KEY", k);
    }
    if let Ok(k) = env::var("ANTHROPIC_API_KEY") {
        cmd.env("ANTHROPIC_API_KEY", k);
    }

    if let Ok(out) = cmd.output() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_draco_output(&stdout, &mut m);
    }

    let elapsed = started.elapsed().as_secs_f64();
    let runs = m.runs.max(1) as f64;
    println!("dataset={draco_repo}/{task}");
    println!("bench=N201 draco");
    println!("implementation=memoryfold streaming binary; DRACO Perplexity deep research");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("runs={}", m.runs);
    println!("mean_accuracy={:.6}", m.accuracy_sum / runs);
    println!("mean_completeness={:.6}", m.completeness_sum / runs);
    println!("mean_objectivity={:.6}", m.objectivity_sum / runs);
    println!("mean_citation={:.6}", m.citation_sum / runs);
    println!("mean_overall={:.6}", m.overall_sum / runs);
    println!("published_baseline_source=arXiv 2602.11685 (DRACO Perplexity)");
    println!("elapsed_s={:.3}", elapsed);
}

fn parse_draco_output(stdout: &str, m: &mut Metrics) {
    for line in stdout.lines() {
        if line.starts_with('{') {
            if let Ok(v) = parse_json::<Value>(line) {
                accumulate(m, &v);
            }
        }
    }
    if let Ok(s) = std::fs::read_to_string("./draco-runs/scores.jsonl") {
        for line in s.lines() {
            if line.starts_with('{') {
                if let Ok(v) = parse_json::<Value>(line) {
                    accumulate(m, &v);
                }
            }
        }
    }
}

fn accumulate(m: &mut Metrics, v: &Value) {
    let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    m.accuracy_sum += f("accuracy");
    m.completeness_sum += f("completeness");
    m.objectivity_sum += f("objectivity");
    m.citation_sum += f("citation");
    m.overall_sum += f("overall");
    m.runs += 1;
}

fn arg_value(flag: &str) -> Option<String> {
    env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

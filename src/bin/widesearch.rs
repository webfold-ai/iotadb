//! N205 — search_evals/widesearch (Perplexity search_evals): 200 broad information-
//! seeking tasks requiring collecting and organizing many independently verifiable facts.
//!
//! Reports per-row f1_by_row (the widesearch metric in the published leaderboard).

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::env;
use std::process::Command;
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    f1_sum: f64,
}

fn main() {
    let search_evals_repo = arg_value("--search-evals-repo")
        .unwrap_or_else(|| "./agent-bench-repos/search_evals".to_string());
    let system = arg_value("--system").unwrap_or_else(|| "openai".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics::default();

    if dry_run {
        println!("dataset=widesearch-seed/widesearch");
        println!("bench=N205 widesearch");
        println!("implementation=memoryfold streaming binary; Perplexity search_evals/WideSearch");
        println!("mode=dry-run");
        println!("elapsed_s={:.3}", started.elapsed().as_secs_f64());
        return;
    }

    let mut cmd = Command::new("uv");
    cmd.args([
        "run",
        "--project",
        &search_evals_repo,
        "python",
        "-m",
        "search_evals",
        "run",
        "--system",
        &system,
        "--suite",
        "widesearch",
        "--runs-dir",
        "./search-evals-runs",
    ]);
    if limit > 0 {
        cmd.args(["--limit", &limit.to_string()]);
    }
    if let Ok(k) = env::var("OPENAI_API_KEY") {
        cmd.env("OPENAI_API_KEY", k);
    }
    if let Ok(k) = env::var("ANTHROPIC_API_KEY") {
        cmd.env("ANTHROPIC_API_KEY", k);
    }
    if let Ok(k) = env::var("PERPLEXITY_API_KEY") {
        cmd.env("PERPLEXITY_API_KEY", k);
    }
    if let Ok(k) = env::var("EXA_API_KEY") {
        cmd.env("EXA_API_KEY", k);
    }

    if let Ok(out) = cmd.output() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        parse_output(&stdout, &mut m);
    }

    let elapsed = started.elapsed().as_secs_f64();
    let avg_f1 = m.f1_sum / m.cases.max(1) as f64;
    println!("dataset=widesearch-seed/widesearch");
    println!("bench=N205 widesearch");
    println!("implementation=memoryfold streaming binary; Perplexity search_evals/WideSearch");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("cases={}", m.cases);
    println!("avg_f1_by_row={:.6}", avg_f1);
    println!(
        "published_baseline_source=Perplexity search_evals README; widesearch arxiv 2508.07999"
    );
    println!("published_baseline=Perplexity Search as Code 0.651 / OpenAI 0.522 / Anthropic 0.590");
    println!("elapsed_s={:.3}", elapsed);
}

fn parse_output(stdout: &str, m: &mut Metrics) {
    for line in stdout.lines() {
        if line.starts_with('{') {
            if let Ok(v) = parse_json::<Value>(line) {
                if let Some(f1) = v.get("f1_by_row").and_then(Value::as_f64) {
                    m.cases += 1;
                    m.f1_sum += f1;
                }
            }
        }
    }
}

fn arg_value(flag: &str) -> Option<String> {
    env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

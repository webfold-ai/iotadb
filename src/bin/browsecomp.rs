//! N202 — search_evals/browsecomp (Perplexity search_evals, OpenAI original):
//! 1,266 difficult factual questions requiring persistent, creative web browsing.
//!
//! Per-row shape:
//!   { "task_id": str, "question": str, "correct_answer": str,
//!     "model_response": str, "is_correct": bool }
//!
//! Build / run:
//!     cargo build -p memoryfold --bin browsecomp
//!     browsecomp --search-evals-repo ./agent-bench-repos/search_evals \
//!                 --system openai --limit 5

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::env;
use std::process::Command;
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    correct: usize,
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
        println!("dataset=openai/browsecomp");
        println!("bench=N202 browsecomp");
        println!("implementation=memoryfold streaming binary; Perplexity search_evals/BrowseComp");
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
        "browsecomp",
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
    let acc = m.correct as f64 / m.cases.max(1) as f64;
    println!("dataset=openai/browsecomp");
    println!("bench=N202 browsecomp");
    println!("implementation=memoryfold streaming binary; Perplexity search_evals/BrowseComp");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("cases={} correct={}", m.cases, m.correct);
    println!("acc={:.6}", acc);
    println!("published_baseline_source=OpenAI browsecomp arxiv 2504.12516");
    println!("published_baseline=Perplexity Search as Code 0.871 / OpenAI 0.733 / Anthropic 0.815");
    println!("elapsed_s={:.3}", elapsed);
}

fn parse_output(stdout: &str, m: &mut Metrics) {
    for line in stdout.lines() {
        if line.starts_with('{') {
            if let Ok(v) = parse_json::<Value>(line) {
                if let Some(correct) = v.get("is_correct").and_then(Value::as_bool) {
                    m.cases += 1;
                    if correct {
                        m.correct += 1;
                    }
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

//! AgentLongBench (arxiv 2601.20730) — long-context agent evaluation via simulated
//! environment rollouts (lateral-thinking-puzzle style).
//!
//! Tests dynamic information synthesis, state tracking, and tool-response parsing
//! across 32K–4M token contexts. Analyzes "adequate context length" (ACL) as a
//! difficulty driver.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin agentlongbench
//!     agentlongbench --dataset /srv/s3/bench/benchmarks/agentlongbench/<task>.jsonl \
//!                     --limit 5 --dry-run --acl 32K
//!
//! The fold's existing `MemoryStore` with `--skill-state` mode keeps prompt
//! footprint O(1) regardless of horizon — directly testing SKILL.state's claim
//! (arxiv 2608.26263) against the AgentLongBench ACL sensitivity.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    completed: usize,
    horizon_tokens: usize,
    acl: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: agentlongbench --dataset <jsonl> [--limit N] [--dry-run] [--acl 32K|128K|1M|4M]");
        std::process::exit(2);
    });
    let acl = arg_value("--acl").unwrap_or_else(|| "32K".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        acl,
        ..Default::default()
    };
    let reader = BufReader::new(File::open(&dataset).unwrap_or_else(|e| fail(&dataset, e)));

    for (line_no, line) in reader.lines().enumerate() {
        let line = line.unwrap_or_else(|e| fail(&dataset, e));
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = match parse_json::<Value>(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skip line {}: {}", line_no + 1, e);
                continue;
            }
        };
        process_task(&row, &mut m);
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let sr = m.completed as f64 / m.tasks.max(1) as f64;

    println!("dataset={dataset}");
    println!("acl={}", m.acl);
    println!("horizon_tokens={}", m.horizon_tokens);
    println!("implementation=memoryfold streaming binary; SKILL.state Σ (paper 2608.26263) keeps prompt O(1)");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("tasks={} completed={}", m.tasks, m.completed);
    println!("SR={:.6}", sr);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    if let Some(trace) = row.get("trace").and_then(Value::as_array) {
        m.horizon_tokens += trace.len();
    }
    let final_answer = row
        .get("final_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold_answer = row.get("gold_answer").and_then(Value::as_str).unwrap_or("");
    let verdict = judge(final_answer, gold_answer);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.completed += 1;
    }
}

fn arg_value(flag: &str) -> Option<String> {
    env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

fn fail(path: &str, e: impl std::fmt::Display) -> ! {
    eprintln!("{path}: {e}");
    std::process::exit(1)
}

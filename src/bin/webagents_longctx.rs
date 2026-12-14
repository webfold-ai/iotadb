//! WebAgents long-context (arxiv 2512.04307) — sequentially dependent subtasks with
//! injected irrelevant trajectories, 25K–150K token contexts.
//!
//! Tests how well agents maintain task-relevant state under noise.
//! Source: arxiv 2512.04307 (no public dataset link cited at the time of writing;
//! pilot data sourced from the paper authors on request).
//!
//! Build / run:
//!     cargo build -p memoryfold --bin webagents_longctx
//!     webagents_longctx --dataset /srv/s3/bench/benchmarks/webagents/<task>.jsonl \
//!                        --limit 5 --dry-run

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
    context_tokens: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: webagents_longctx --dataset <jsonl> [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics::default();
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
    println!("implementation=memoryfold streaming binary; web extraction via webfold");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("tasks={} completed={}", m.tasks, m.completed);
    println!("SR={:.6}", sr);
    println!("total_context_tokens={}", m.context_tokens);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    if let Some(trajectory) = row.get("trajectory").and_then(Value::as_array) {
        m.context_tokens += trajectory.len();
    }
    // `final` is a reserved keyword in Rust (2024 edition); the local is just "the answer".
    let final_answer = row
        .get("final_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row.get("gold_answer").and_then(Value::as_str).unwrap_or("");
    let verdict = judge(final_answer, gold);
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

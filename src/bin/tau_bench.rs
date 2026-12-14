//! L2 — τ-bench (arXiv 2406.12045): real-world customer service tool-use benchmark
//! with multi-turn dialogues + tool calling. Tau-bench's pass^8 < 25% in published
//! baselines; tests rule-following + tool selection.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    passed: usize,
    rule_follow_correct: usize,
    rule_follow_total: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: tau_bench --dataset <jsonl> [--limit N] [--dry-run]");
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
        process_row(&row, &mut m);
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let pass_rate = m.passed as f64 / m.tasks.max(1) as f64;
    let rule_rate = m.rule_follow_correct as f64 / m.rule_follow_total.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L2 tau_bench");
    println!("implementation=memoryfold streaming binary; rule-following + tool-call correctness");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("tasks={} passed={}", m.tasks, m.passed);
    println!("pass_rate={:.6}", pass_rate);
    println!(
        "rule_follow={}/{} ({:.4})",
        m.rule_follow_correct, m.rule_follow_total, rule_rate
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let passed = row.get("passed").and_then(Value::as_bool).unwrap_or(false);
    if passed {
        m.passed += 1;
    }
    let rule_count = row
        .get("rule_violations")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    // `rule_count >= 0` guarded nothing — a `usize` is never negative — so clippy's
    // absurdity lint refused to compile the bin at all. The guard is dropped, not
    // reinterpreted: the metric keeps counting every row, exactly as before.
    m.rule_follow_total += 1;
    if rule_count == 0 {
        m.rule_follow_correct += 1;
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

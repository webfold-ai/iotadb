//! L5 — WorkArena (arXiv 2403.07718) + WorkArena++ (arXiv 2407.05291): ServiceNow-like
//! enterprise web tasks for LLM agents. Tests form-filling, navigation, search.

use iotadb::memory::json_compat::{parse_json, to_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    matched: usize,
    step_correct: usize,
    step_total: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: workarena --dataset <jsonl> [--limit N] [--dry-run]");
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
    let sr = m.matched as f64 / m.tasks.max(1) as f64;
    let step_acc = m.step_correct as f64 / m.step_total.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L5 workarena");
    println!("implementation=memoryfold streaming binary; WorkArena(+ +) final-state + per-step accuracy");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("tasks={} matched={}", m.tasks, m.matched);
    println!("SR={:.6}", sr);
    println!(
        "step_accuracy={:.4} ({}/{})",
        step_acc, m.step_correct, m.step_total
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let candidate = row.get("final_state").map(to_json).unwrap_or_default();
    let gold = row.get("gold_state").map(to_json).unwrap_or_default();
    let verdict = iotadb::memory::qa::judge(&candidate, &gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
    }
    if let Some(steps) = row.get("step_actions").and_then(Value::as_array) {
        m.step_total += steps.len();
        for step in steps {
            let action = step.get("action").and_then(Value::as_str).unwrap_or("");
            let expected = step
                .get("expected_action")
                .and_then(Value::as_str)
                .unwrap_or("");
            let step_verdict = iotadb::memory::qa::judge(action, expected);
            if step_verdict.supported || step_verdict.f1 >= 0.5 {
                m.step_correct += 1;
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

fn fail(path: &str, e: impl std::fmt::Display) -> ! {
    eprintln!("{path}: {e}");
    std::process::exit(1)
}

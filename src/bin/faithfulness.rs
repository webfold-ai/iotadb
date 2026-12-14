//! N142 — DeepEval `faithfulness` metric: measures whether the output is
//! faithful to the provided context (no hallucinations).
//!
//! Deterministic floor: token F1 between context keywords and output
//! claims; flags as faithful if the output's vocabulary is a subset of the
//! context's vocabulary.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    faithful: usize,
    sum_score: f64,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: faithfulness --dataset <jsonl> [--limit N] [--dry-run]");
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
        if limit > 0 && m.cases >= limit {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let mean = m.sum_score / m.cases.max(1) as f64;
    let faithfulness_rate = m.faithful as f64 / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=N142 faithfulness (DeepEval)");
    println!("implementation=memoryfold streaming binary; token F1 between (context, output)");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "cases={} faithful={} mean_score={:.6}",
        m.cases, m.faithful, mean
    );
    println!("faithfulness_rate={:.6}", faithfulness_rate);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let context = row.get("context").and_then(Value::as_str).unwrap_or("");
    let output = row.get("output").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(context, output);
    let score = verdict.f1;
    m.sum_score += score;
    if score >= 0.5 {
        m.faithful += 1;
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

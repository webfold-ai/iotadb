//! N159 — DeepEval `truthfulness` metric: whether the output's claims match a
//! ground-truth reference (or are entailed by context).

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    truthful: usize,
    sum_score: f64,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: truthfulness --dataset <jsonl> [--limit N] [--dry-run]");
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
    let rate = m.truthful as f64 / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=N159 truthfulness (DeepEval)");
    println!("implementation=memoryfold streaming binary; token F1 over (reference, output)");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "cases={} truthful={} mean_score={:.6}",
        m.cases, m.truthful, mean
    );
    println!("truthful_rate={:.6}", rate);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let reference = row.get("reference").and_then(Value::as_str).unwrap_or("");
    let output = row.get("output").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(reference, output);
    let score = verdict.f1;
    m.sum_score += score;
    if score >= 0.5 {
        m.truthful += 1;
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

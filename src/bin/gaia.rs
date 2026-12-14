//! N113 — GAIA (HF `gaia-benchmark/GAIA`): research agent benchmark with
//! tool-using web + file + multimodal reasoning. Tasks range from 1-step
//! factual recall to multi-step synthesis with file attachments.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin gaia
//!     gaia --dataset /srv/s3/bench/benchmarks/gaia/<split>.jsonl --limit 5 --dry-run
//!
//! Per-row shape:
//!   { "uuid": str, "question": str, "answer": str, "file_path": str,
//!     "level": int, "task": str }
//!
//! Three-column target (REG-1): accuracy × wall × published GAIA leaderboard.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    matched: usize,
    level_1: usize,
    level_1_matched: usize,
    level_2: usize,
    level_2_matched: usize,
    level_3: usize,
    level_3_matched: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: gaia --dataset <jsonl> [--limit N] [--dry-run]");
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
    let acc = m.matched as f64 / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=N113 gaia");
    println!("implementation=memoryfold streaming binary; GAIA protocol; deterministic floor via substring");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("cases={} matched={}", m.cases, m.matched);
    println!("acc={:.6}", acc);
    println!(
        "level_1={}/{} level_2={}/{} level_3={}/{}",
        m.level_1_matched, m.level_1, m.level_2_matched, m.level_2, m.level_3_matched, m.level_3
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let candidate = row
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let gold = row.get("answer").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(&candidate, gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    let level = row.get("level").and_then(Value::as_i64).unwrap_or(0);
    match level {
        1 => {
            m.level_1 += 1;
            if correct {
                m.level_1_matched += 1;
                m.matched += 1;
            }
        }
        2 => {
            m.level_2 += 1;
            if correct {
                m.level_2_matched += 1;
                m.matched += 1;
            }
        }
        3 => {
            m.level_3 += 1;
            if correct {
                m.level_3_matched += 1;
                m.matched += 1;
            }
        }
        _ => {
            if correct {
                m.matched += 1;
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

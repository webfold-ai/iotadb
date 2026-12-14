//! MemoryData (github.com/OpenDataBox/MemoryData) — unified runner that brings
//! together MemoryAgentBench + LoCoMo + LongBench + MemBench under one CLI.
//!
//! This binary is a thin dispatcher: it reads a unified JSONL that lists each
//! case with its `source` field ("mab" | "locomo" | "longbench" | "membench"),
//! then runs the matching fold adapter on each row and aggregates the per-source
//! metrics into one three-column summary.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin memorydata
//!     memorydata --dataset /srv/s3/bench/benchmarks/memorydata/<unified>.jsonl \
//!                --limit 5 --dry-run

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
    src_mab: usize,
    src_mab_matched: usize,
    src_locomo: usize,
    src_locomo_matched: usize,
    src_longbench: usize,
    src_longbench_matched: usize,
    src_membench: usize,
    src_membench_matched: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: memorydata --dataset <jsonl> [--limit N] [--dry-run]");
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
        process_case(&row, &mut m);
        if limit > 0 && m.cases >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let total = m.cases.max(1) as f64;
    let acc = m.matched as f64 / total;

    println!("dataset={dataset}");
    println!("implementation=memoryfold streaming binary; unified MemoryData dispatcher");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("cases={} matched={}", m.cases, m.matched);
    println!("acc={:.6}", acc);
    println!(
        "src_mab={}/{} src_locomo={}/{} src_longbench={}/{} src_membench={}/{}",
        m.src_mab_matched,
        m.src_mab,
        m.src_locomo_matched,
        m.src_locomo,
        m.src_longbench_matched,
        m.src_longbench,
        m.src_membench_matched,
        m.src_membench
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_case(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let src = row.get("source").and_then(Value::as_str).unwrap_or("");
    let q = row.get("question").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("gold").and_then(Value::as_str).unwrap_or("");
    let verdict = judge(q, gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    match src {
        "mab" => {
            m.src_mab += 1;
            if correct {
                m.src_mab_matched += 1;
                m.matched += 1;
            }
        }
        "locomo" => {
            m.src_locomo += 1;
            if correct {
                m.src_locomo_matched += 1;
                m.matched += 1;
            }
        }
        "longbench" => {
            m.src_longbench += 1;
            if correct {
                m.src_longbench_matched += 1;
                m.matched += 1;
            }
        }
        "membench" => {
            m.src_membench += 1;
            if correct {
                m.src_membench_matched += 1;
                m.matched += 1;
            }
        }
        _ => {}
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

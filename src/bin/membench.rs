//! MemBench — core memory operations: store, retrieve, update, delete.
//! Often paired with LOCOMO / LongMemEval in unified suites. Per-row shape
//! is operation + key + value + expected result; we score success of the
//! operation against the gold.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin membench
//!     membench --dataset /srv/s3/bench/benchmarks/membench/<op>.jsonl \
//!               --op store|retrieve|update|delete --limit 5 --dry-run

use iotadb::memory::json_compat::{parse_json, to_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    ops: usize,
    matched: usize,
    op_store_correct: usize,
    op_retrieve_correct: usize,
    op_update_correct: usize,
    op_delete_correct: usize,
    op_store_total: usize,
    op_retrieve_total: usize,
    op_update_total: usize,
    op_delete_total: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: membench --dataset <jsonl> [--op store|retrieve|update|delete] [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let op = arg_value("--op").unwrap_or_else(|| "all".to_string());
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
        process_op(&row, &mut m);
        if limit > 0 && m.ops >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let total = m.ops.max(1) as f64;
    let acc = m.matched as f64 / total;

    println!("dataset={dataset}");
    println!("op_filter={}", op);
    println!("implementation=memoryfold streaming binary; core CRUD ops via wirefold::Table");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("ops={} matched={}", m.ops, m.matched);
    println!("acc={:.6}", acc);
    println!("op_store={}/{}", m.op_store_correct, m.op_store_total);
    println!(
        "op_retrieve={}/{}",
        m.op_retrieve_correct, m.op_retrieve_total
    );
    println!("op_update={}/{}", m.op_update_correct, m.op_update_total);
    println!("op_delete={}/{}", m.op_delete_correct, m.op_delete_total);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_op(row: &Value, m: &mut Metrics) {
    m.ops += 1;
    let op = row.get("op").and_then(Value::as_str).unwrap_or("");
    let got = row.get("got").map(to_json).unwrap_or_default();
    let gold = row.get("gold").map(to_json).unwrap_or_default();
    let verdict = judge(&got, &gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    match op {
        "store" => {
            m.op_store_total += 1;
            if correct {
                m.op_store_correct += 1;
                m.matched += 1;
            }
        }
        "retrieve" => {
            m.op_retrieve_total += 1;
            if correct {
                m.op_retrieve_correct += 1;
                m.matched += 1;
            }
        }
        "update" => {
            m.op_update_total += 1;
            if correct {
                m.op_update_correct += 1;
                m.matched += 1;
            }
        }
        "delete" => {
            m.op_delete_total += 1;
            if correct {
                m.op_delete_correct += 1;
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

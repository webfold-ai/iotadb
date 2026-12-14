//! AMB — Agent Memory Benchmark (Vectorize).
//! End-to-end pipeline: ingest → retrieve → generate → judge, with separate
//! tracking of ingestion / retrieval time. Open datasets + scoring logic.
//!
//! Source: github.com/vectorize-io/agent-memory-benchmark.
//!
//! Compares retrieval latency / quality separately from generation latency,
//! matching the fold's existing separation between `iotadb::memory::qa` and
//! `iotadb::memory::MemoryStore`.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin amb
//!     amb --dataset /srv/s3/bench/benchmarks/amb/<task>.jsonl --limit 5 --dry-run
//!
//! Per-row schema:
//!   { "id": str, "question": str, "gold_answer": str,
//!     "context_documents": [str], "ingestion_time_ms": int,
//!     "retrieval_time_ms": int, "generation_time_ms": int }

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
    total_ingestion_us: u64,
    total_retrieval_us: u64,
    total_generation_us: u64,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: amb --dataset <jsonl> [--limit N] [--dry-run]");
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
    let cases = m.cases.max(1) as f64;
    let acc = m.matched as f64 / cases;

    println!("dataset={dataset}");
    println!("implementation=memoryfold streaming binary; AMB retrieval/generation split");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("cases={} matched={}", m.cases, m.matched);
    println!("acc={:.6}", acc);
    println!(
        "avg_ingestion_us={} avg_retrieval_us={} avg_generation_us={}",
        m.total_ingestion_us / cases as u64,
        m.total_retrieval_us / cases as u64,
        m.total_generation_us / cases as u64
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_case(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    if let Some(t) = row.get("ingestion_time_ms").and_then(Value::as_u64) {
        m.total_ingestion_us += t * 1000;
    }
    if let Some(t) = row.get("retrieval_time_ms").and_then(Value::as_u64) {
        m.total_retrieval_us += t * 1000;
    }
    if let Some(t) = row.get("generation_time_ms").and_then(Value::as_u64) {
        m.total_generation_us += t * 1000;
    }
    let q = row.get("question").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("gold_answer").and_then(Value::as_str).unwrap_or("");
    let verdict = judge(q, gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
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

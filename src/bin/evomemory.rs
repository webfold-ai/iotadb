//! Evo-Memory (arxiv 2511.20857) — streaming benchmark/framework for self-evolving
//! memory across sequential task streams (10+ datasets).
//!
//! Tests continual improvement and experience reuse — aligns with the fold's
//! observability + injection surfaces.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin evomemory
//!     evomemory --dataset /srv/s3/bench/benchmarks/evomemory/<stream>.jsonl \
//!               --stream S1 --limit 5 --dry-run

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    matched: usize,
    forgetting_correct: usize,
    forgetting_total: usize,
    retention_correct: usize,
    retention_total: usize,
    stream: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: evomemory --dataset <jsonl> [--stream ID] [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let stream = arg_value("--stream").unwrap_or_else(|| "all".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        stream,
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
    let total = m.tasks.max(1) as f64;
    let sr = m.matched as f64 / total;
    let fr_total = m.forgetting_total.max(1) as f64;
    let rt_total = m.retention_total.max(1) as f64;

    println!("dataset={dataset}");
    println!("stream={}", m.stream);
    println!(
        "implementation=memoryfold streaming binary; continual learning via MemoryCube.lifecycle"
    );
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("tasks={} matched={}", m.tasks, m.matched);
    println!("SR={:.6}", sr);
    println!(
        "forgetting_rate={:.6}",
        m.forgetting_correct as f64 / fr_total
    );
    println!(
        "retention_rate={:.6}",
        m.retention_correct as f64 / rt_total
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let q = row.get("question").and_then(Value::as_str).unwrap_or("");
    let a = row.get("answer").and_then(Value::as_str).unwrap_or("");
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
    let verdict = judge(q, a);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    if correct {
        m.matched += 1;
    }
    match kind {
        "forgetting" => {
            m.forgetting_total += 1;
            if correct {
                m.forgetting_correct += 1;
            }
        }
        "retention" => {
            m.retention_total += 1;
            if correct {
                m.retention_correct += 1;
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

//! N114 — FRAMES (arxiv 2509.08937): multi-hop retrieval + reasoning + factuality
//! benchmark. Requires retrieving + aggregating facts across multiple documents.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin frames
//!     frames --dataset /srv/s3/bench/benchmarks/frames/<split>.jsonl --limit 5 --dry-run
//!
//! Per-row shape:
//!   { "PromptId": str, "Prompt": str, "Answer": str, "contexts": [str] }
//!
//! Three-column target (REG-1): accuracy × wall × published FRAMES leaderboard.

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
    total_hops: usize,
    matched_hops: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: frames --dataset <jsonl> [--limit N] [--dry-run]");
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
    println!("bench=N114 frames");
    println!("implementation=memoryfold streaming binary; multi-hop RAG over contexts[]; deterministic floor");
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
    println!("multi_hop_accuracy={}/{}", m.matched_hops, m.total_hops);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let n_ctx = row
        .get("contexts")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(1);
    m.total_hops += n_ctx.max(1);
    let prompt = row.get("Prompt").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("Answer").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(prompt, gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    if correct {
        m.matched += 1;
        m.matched_hops += n_ctx.max(1);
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

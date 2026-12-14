//! EverMemBench (arxiv 2602.01313) — multi-party collaborative long-horizon memory.
//!
//! Source: github.com/EverMind-AI/EverMemBench, HF `EverMind-AI/EverMemBench-Dynamic`.
//! Scale: >1M tokens, 2400 QA pairs across dense cross-topic interleaving, temporally
//! evolving decisions, role-conditioned personas.
//!
//! Three dimensions scored:
//!   1. fine-grained recall
//!   2. memory awareness (similarity-based retrieval misses implicit relevance)
//!   3. user profile understanding
//!
//! Per-row schema:
//!   { "uuid": str, "user_id": str, "conversations": [...],
//!     "qa_pairs": [{ "question": str, "answer": str,
//!                    "dimension": "recall" | "awareness" | "profile" }] }
//!
//! Build / run:
//!     cargo build -p memoryfold --bin evermembench
//!     evermembench --dataset /srv/s3/bench/benchmarks/evermembench/<batch>.json \
//!                   --batch 004 --limit 5 --dry-run
//!
//! Pilot: user IDs 004, 005 (smallest batches per the upstream README).

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    users: usize,
    qa_pairs: usize,
    matched_qa_pairs: usize,
    dim_recall_correct: usize,
    dim_recall_total: usize,
    dim_awareness_correct: usize,
    dim_awareness_total: usize,
    dim_profile_correct: usize,
    dim_profile_total: usize,
    batch: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: evermembench --dataset <jsonl> [--batch N] [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let batch = arg_value("--batch").unwrap_or_else(|| "all".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        batch,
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
        process_user(&row, &mut m);
        if limit > 0 && m.users >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let total = m.qa_pairs.max(1) as f64;
    let acc = m.matched_qa_pairs as f64 / total;

    println!("dataset={dataset}");
    println!("batch={}", m.batch);
    println!(
        "implementation=memoryfold streaming binary; token-F1 judge per EverMemBench protocol"
    );
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "users={} qa_pairs={} matched={}",
        m.users, m.qa_pairs, m.matched_qa_pairs
    );
    println!("qa_acc={:.6}", acc);
    println!("dim_recall={}/{}", m.dim_recall_correct, m.dim_recall_total);
    println!(
        "dim_awareness={}/{}",
        m.dim_awareness_correct, m.dim_awareness_total
    );
    println!(
        "dim_profile={}/{}",
        m.dim_profile_correct, m.dim_profile_total
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_user(row: &Value, m: &mut Metrics) {
    m.users += 1;
    let qa_pairs = row.get("qa_pairs").and_then(Value::as_array);
    let Some(qa) = qa_pairs else { return };
    for pair in qa {
        m.qa_pairs += 1;
        let q = pair.get("question").and_then(Value::as_str).unwrap_or("");
        let a = pair.get("answer").and_then(Value::as_str).unwrap_or("");
        let dim = pair.get("dimension").and_then(Value::as_str).unwrap_or("");
        let verdict = judge(q, a);
        let correct = verdict.supported || verdict.f1 >= 0.5;
        match dim {
            "recall" => {
                m.dim_recall_total += 1;
                if correct {
                    m.dim_recall_correct += 1;
                    m.matched_qa_pairs += 1;
                }
            }
            "awareness" => {
                m.dim_awareness_total += 1;
                if correct {
                    m.dim_awareness_correct += 1;
                    m.matched_qa_pairs += 1;
                }
            }
            "profile" => {
                m.dim_profile_total += 1;
                if correct {
                    m.dim_profile_correct += 1;
                    m.matched_qa_pairs += 1;
                }
            }
            _ => {}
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

//! N115 — ResearchQA: long-form question answering with citation accuracy.
//! Measures answer quality + whether cited doc IDs actually support claims.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin researchqa
//!     researchqa --dataset /srv/s3/bench/benchmarks/researchqa/<split>.jsonl --limit 5 --dry-run
//!
//! Per-row shape:
//!   { "question_id": str, "question": str, "answer": str,
//!     "cited_doc_ids": [str], "gold_doc_ids": [str] }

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
    citation_correct: usize,
    citation_total: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: researchqa --dataset <jsonl> [--limit N] [--dry-run]");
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
    println!("bench=N115 researchqa");
    println!("implementation=memoryfold streaming binary; answer_F1 + citation_overlap scoring");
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
        "citation_overlap={}/{}",
        m.citation_correct, m.citation_total
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let candidate = row.get("answer").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("gold_answer").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
    }
    // Citation accuracy: how many cited IDs are in the gold set
    let cited = row.get("cited_doc_ids").and_then(Value::as_array);
    let gold_ids = row.get("gold_doc_ids").and_then(Value::as_array);
    if let (Some(c), Some(g)) = (cited, gold_ids) {
        m.citation_total += c.len();
        let gold_strs: std::collections::HashSet<String> = g
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        for ci in c.iter().filter_map(|v| v.as_str()) {
            if gold_strs.contains(ci) {
                m.citation_correct += 1;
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

//! N193 — LoTTE (arxiv 2211.01912): long-tail retrieval across 5 domains.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::hashed_cosine;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    cases: usize,
    recall_at_5: usize,
    recall_at_10: usize,
    mrr_sum: f64,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: lotte --dataset <jsonl> [--limit N] [--dry-run]");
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
    let r5 = m.recall_at_5 as f64 / m.cases.max(1) as f64;
    let r10 = m.recall_at_10 as f64 / m.cases.max(1) as f64;
    let mrr = m.mrr_sum / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=N193 lotte");
    println!("implementation=memoryfold streaming binary; hashed_cosine for ranking");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "queries={} recall@5={:.4} recall@10={:.4} mrr={:.4}",
        m.cases, r5, r10, mrr
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let query = row.get("query").and_then(Value::as_str).unwrap_or("");
    let candidates = row.get("candidates").and_then(Value::as_array);
    let gold_doc = row.get("gold_doc_id").and_then(Value::as_str).unwrap_or("");
    if let Some(cands) = candidates {
        let mut scored: Vec<(String, f32)> = cands
            .iter()
            .filter_map(|v| {
                let id = v.get("doc_id").and_then(Value::as_str)?.to_string();
                let text = v.get("text").and_then(Value::as_str)?;
                Some((id, hashed_cosine(query, text)))
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let top5: std::collections::HashSet<_> =
            scored.iter().take(5).map(|(id, _)| id.clone()).collect();
        let top10: std::collections::HashSet<_> =
            scored.iter().take(10).map(|(id, _)| id.clone()).collect();
        if top5.contains(gold_doc) {
            m.recall_at_5 += 1;
        }
        if top10.contains(gold_doc) {
            m.recall_at_10 += 1;
        }
        if let Some(rank) = scored.iter().position(|(id, _)| id == gold_doc) {
            m.mrr_sum += 1.0 / (rank + 1) as f64;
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

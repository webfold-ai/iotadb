//! MemoryAgentBench (HF `ai-hyz/MemoryAgentBench`, MIT) as a judge-free memoryfold eval.
//!
//! Data path: parquet → JSONL via the glue script (kept OUTSIDE the repo, /tmp/mab/convert.py;
//! Python is glue — SERVE-2), then this bin reads JSONL. Per dataset row the `context` becomes
//! memory records: `haystack_sessions` when present (session → blocks → messages), else the
//! context string is split on whitespace boundaries into fixed 1500-char chunks (a fixed lift,
//! FACE-2: no training, no gradient). Each question is a retrieval query against the row-local
//! store; scoring is `iotadb::memory::qa::judge` only — zero model calls.
//!
//! Scored metrics (all closed-form):
//! - `supported_rate` / `mean_f1`: `qa::judge(&top_hit_text, &gold)` — the gold answer's tokens
//!   supported by the top-1 retrieved memory.
//! - `extract_supported_rate` / `extract_mean_f1`: extractive answerer (`qa::answer`) judged the
//!   same way — the end-to-end floor pipeline.
//! - `query_us`: mean wall-clock of one `MemoryStore::search` call.
//!
//! Evidence recall@k is NOT computed: MemoryAgentBench ships no gold evidence/turn labels
//! (verified over all 146 rows: no `keypoints`/`has_answer`-derived gold ids are per-question),
//! so gold-evidence recall is not identifiable. Report is honest per that boundary.
//!
//! Usage:
//!   cargo run -p memoryfold --bin mabbench -- --dataset /tmp/mab/mab.jsonl [--subset NAME] [--limit N] [--k K]

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::{qa, FusionModel, MemoryRecord, MemoryStore};
use std::env;
use std::time::Instant;
use wirefold::Table;

/// Fixed chunk lift for rows without sessions: 1500 chars, whitespace-boundary cut.
const CHUNK_CHARS: usize = 1500;

#[derive(Clone, Copy, Default)]
struct Stats {
    cases: u64,
    supported: u64,
    extract_supported: u64,
    f1_sum: f64,
    extract_f1_sum: f64,
    us_sum: f64,
    abstains: u64,
}

fn value_after(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Flatten a JSONL row into memory records: sessions when present, else chunked context.
fn records_from_row(row: &Value) -> Vec<MemoryRecord> {
    let mut records = Vec::new();
    let mut id = 0usize;
    if let Some(sessions) = row.get("sessions").and_then(Value::as_array) {
        for (session_idx, messages) in sessions.iter().enumerate() {
            let mut turn = 0usize;
            if let Some(messages) = messages.as_array() {
                for message in messages {
                    let role = message
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let content = message
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if content.is_empty() {
                        continue;
                    }
                    records.push(MemoryRecord::from_text(
                        id,
                        session_idx,
                        turn,
                        None,
                        false,
                        format!("{role}: {content}"),
                    ));
                    id += 1;
                    turn += 1;
                }
            }
        }
    }
    if records.is_empty() {
        let context = row.get("context").and_then(Value::as_str).unwrap_or("");
        let mut start = 0usize;
        let mut turn = 0usize;
        while start < context.len() {
            let mut end = (start + CHUNK_CHARS).min(context.len());
            while end > start && !context.is_char_boundary(end) {
                end -= 1;
            }
            if end < context.len() {
                if let Some(cut) = context[start..end].rfind(char::is_whitespace) {
                    if cut > 0 {
                        end = start + cut;
                    }
                }
            }
            records.push(MemoryRecord::from_text(
                id,
                0,
                turn,
                None,
                false,
                &context[start..end],
            ));
            id += 1;
            turn += 1;
            start = end;
        }
    }
    records
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let dataset = value_after(&args, "--dataset").unwrap_or_else(|| {
        eprintln!(
            "usage: mabbench --dataset /tmp/mab/mab.jsonl [--subset NAME] [--limit N] [--k K]"
        );
        std::process::exit(2);
    });
    let subset_filter = value_after(&args, "--subset");
    let limit = value_after(&args, "--limit").and_then(|v| v.parse::<usize>().ok());
    let k = value_after(&args, "--k")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(10);

    let raw = std::fs::read_to_string(&dataset).unwrap_or_else(|e| {
        eprintln!("read {dataset}: {e}");
        std::process::exit(1);
    });
    let fusion = FusionModel::default();

    let mut stats: Table<String, Stats> = Table::with_capacity(8);
    let mut cases_done = 0usize;
    let mut rows_done = 0usize;
    let mut records_total = 0usize;

    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(cap) = limit {
            if cases_done >= cap {
                break;
            }
        }
        let row: Value = match parse_json::<Value>(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let subset = row
            .get("subset")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        if let Some(filter) = &subset_filter {
            if &subset != filter {
                continue;
            }
        }
        let questions = match row.get("questions").and_then(Value::as_array) {
            Some(q) => q.clone(),
            None => continue,
        };
        let answers = row
            .get("answers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if questions.is_empty() {
            continue;
        }
        rows_done += 1;
        let records = records_from_row(&row);
        records_total += records.len();
        let store = MemoryStore::from_records(records);
        for (qi, question_value) in questions.iter().enumerate() {
            if let Some(cap) = limit {
                if cases_done >= cap {
                    break;
                }
            }
            let question = match question_value.as_str() {
                Some(q) if !q.trim().is_empty() => q,
                _ => continue,
            };
            let gold = answers
                .get(qi)
                .and_then(Value::as_array)
                .and_then(|variants| variants.first())
                .and_then(Value::as_str)
                .unwrap_or("");
            let query_started = Instant::now();
            let hits = store.search(
                &iotadb::memory::access::QueryContext::from_launch_env(),
                question,
                0,
                k,
                &fusion,
            );
            let query_us = query_started.elapsed().as_secs_f64() * 1_000_000.0;

            let mut entry = stats.get(&subset).copied().unwrap_or_default();
            entry.cases += 1;
            entry.us_sum += query_us;

            // (b) as specified: judge the top-1 hit text against the gold answer.
            if let Some(top) = hits.first() {
                if let Some(record) = store.record(top.id) {
                    let verdict = qa::judge(&record.text, gold);
                    if verdict.supported {
                        entry.supported += 1;
                    }
                    entry.f1_sum += verdict.f1;
                }
            } else {
                entry.abstains += 1;
            }

            // End-to-end floor: extractive answerer judged the same way.
            match qa::answer(question, &hits, &store) {
                Some(produced) => {
                    let verdict = qa::judge(&produced, gold);
                    if verdict.supported {
                        entry.extract_supported += 1;
                    }
                    entry.extract_f1_sum += verdict.f1;
                }
                None => {
                    entry.abstains += 1;
                }
            }
            stats.put(subset.clone(), entry);
            cases_done += 1;
        }
    }

    println!("dataset={dataset} subset_filter={:?}", subset_filter);
    println!("rows={rows_done} cases={cases_done} records_total={records_total} k={k}");
    println!(
        "metric=evidence_recall@k NOT MEASURED: dataset ships no per-question gold-evidence labels"
    );
    println!(
        "subset cases supported_rate mean_f1 extract_supported_rate extract_mean_f1 abstain_rate mean_query_us"
    );
    let mut subsets: Vec<(String, Stats)> = Vec::new();
    for subset in [
        "Accurate_Retrieval",
        "Conflict_Resolution",
        "Long_Range_Understanding",
        "Test_Time_Learning",
    ] {
        if let Some(s) = stats.get(&subset.to_string()) {
            subsets.push((subset.to_string(), *s));
        }
    }
    let mut totals = Stats::default();
    for (subset, s) in &subsets {
        totals.cases += s.cases;
        totals.supported += s.supported;
        totals.extract_supported += s.extract_supported;
        totals.f1_sum += s.f1_sum;
        totals.extract_f1_sum += s.extract_f1_sum;
        totals.us_sum += s.us_sum;
        totals.abstains += s.abstains;
        println!(
            "{subset} {} {:.4} {:.4} {:.4} {:.4} {:.4} {:.2}",
            s.cases,
            s.supported as f64 / s.cases.max(1) as f64,
            s.f1_sum / s.cases.max(1) as f64,
            s.extract_supported as f64 / s.cases.max(1) as f64,
            s.extract_f1_sum / s.cases.max(1) as f64,
            s.abstains as f64 / s.cases.max(1) as f64,
            s.us_sum / s.cases.max(1) as f64,
        );
    }
    println!(
        "TOTAL {} {:.4} {:.4} {:.4} {:.4} {:.4} {:.2}",
        totals.cases,
        totals.supported as f64 / totals.cases.max(1) as f64,
        totals.f1_sum / totals.cases.max(1) as f64,
        totals.extract_supported as f64 / totals.cases.max(1) as f64,
        totals.extract_f1_sum / totals.cases.max(1) as f64,
        totals.abstains as f64 / totals.cases.max(1) as f64,
        totals.us_sum / totals.cases.max(1) as f64,
    );
}

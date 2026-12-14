//! L9 — BigPatent (arXiv 1906.03741, Google): 1.3M patent records for summarization.
//! Tests abstractive summarization of patent descriptions.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    patents: usize,
    sum_f1: f64,
    bleu_proxy: f64,
    rouge_proxy: f64,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: bigpatent --dataset <jsonl> [--limit N] [--dry-run]");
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
        if limit > 0 && m.patents >= limit {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let mean_f1 = m.sum_f1 / m.patents.max(1) as f64;
    let mean_bleu = m.bleu_proxy / m.patents.max(1) as f64;
    let mean_rouge = m.rouge_proxy / m.patents.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L9 bigpatent");
    println!("implementation=memoryfold streaming binary; patent summarization floor");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("patents={}", m.patents);
    println!("mean_F1={:.6}", mean_f1);
    println!("mean_BLEU_proxy={:.6}", mean_bleu);
    println!("mean_ROUGE_proxy={:.6}", mean_rouge);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.patents += 1;
    let candidate = row.get("summary").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("abstract").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    m.sum_f1 += verdict.f1;
    // BLEU proxy: precision via unigram overlap
    let pred_tokens: Vec<&str> = candidate.split_whitespace().collect();
    let gold_tokens: Vec<&str> = gold.split_whitespace().collect();
    if !pred_tokens.is_empty() {
        let overlap = pred_tokens
            .iter()
            .filter(|t| gold_tokens.contains(t))
            .count();
        m.bleu_proxy += overlap as f64 / pred_tokens.len() as f64;
    }
    // ROUGE proxy: recall via unigram overlap
    if !gold_tokens.is_empty() {
        let overlap = gold_tokens
            .iter()
            .filter(|t| pred_tokens.contains(t))
            .count();
        m.rouge_proxy += overlap as f64 / gold_tokens.len() as f64;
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

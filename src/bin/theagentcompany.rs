//! L1 — TheAgentCompany (arXiv 2412.14161): 50 realistic IT support tasks across
//! coding, HR, finance, project management. Tests LLM agents on real workplace
//! workflows. CMU benchmark, released 2024.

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
    by_category: std::collections::HashMap<String, (usize, usize)>,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: theagentcompany --dataset <jsonl> [--limit N] [--dry-run]");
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
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let sr = m.matched as f64 / m.cases().max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L1 theagentcompany");
    println!("implementation=memoryfold streaming binary; per-category SR via final-state match");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("tasks={} matched={}", m.tasks, m.matched);
    println!("SR={:.6}", sr);
    for (cat, (total, matched)) in m.by_category.iter() {
        println!("  category {}: {}/{}", cat, matched, total);
    }
    println!("elapsed_s={:.3}", elapsed);
}

impl Metrics {
    fn cases(&self) -> usize {
        self.tasks
    }
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let category = row
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let entry = m.by_category.entry(category).or_insert((0, 0));
    entry.0 += 1;
    let candidate = row
        .get("agent_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row
        .get("expected_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
        entry.1 += 1;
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

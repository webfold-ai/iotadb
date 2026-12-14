//! L19 — PowerShell NL→cmdlet translation (NL2PS) benchmark. Tests LLM agents on
//! natural-language intent → PowerShell cmdlet translation. Few public datasets
//! for PS specifically; closest analogs are NL2Bash + HumanEval-X PowerShell
//! partition.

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
    execution_correct: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: ps_nl2cmd --dataset <jsonl> [--limit N] [--dry-run]");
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
    let exact_acc = m.matched as f64 / m.cases.max(1) as f64;
    let exec_acc = m.execution_correct as f64 / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L19 ps_nl2cmd");
    println!("implementation=memoryfold streaming binary; PowerShell intent translation exact-match + execution-correctness floor");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "cases={} matched={} execution_correct={}",
        m.cases, m.matched, m.execution_correct
    );
    println!("exact_acc={:.6}", exact_acc);
    println!("execution_acc={:.6}", exec_acc);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let candidate = row
        .get("predicted_cmdlet")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row.get("gold_cmdlet").and_then(Value::as_str).unwrap_or("");
    if !candidate.is_empty() && !gold.is_empty() && normalize_ps(candidate) == normalize_ps(gold) {
        m.matched += 1;
    }
    let exec_correct = row
        .get("execution_passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if exec_correct {
        m.execution_correct += 1;
    }
}

fn normalize_ps(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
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

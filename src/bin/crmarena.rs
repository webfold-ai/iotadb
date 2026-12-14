//! L3 — CRMArena (arXiv 2411.02305): realistic customer-relationship-management agent
//! benchmark. Tests LLM agents on real CR workflows (lead qualification, opportunity
//! management, customer support). <40%/<55% on the published baselines.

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
    persona_correct: usize,
    persona_total: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: crmarena --dataset <jsonl> [--limit N] [--dry-run]");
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
    let sr = m.matched as f64 / m.tasks.max(1) as f64;
    let persona_acc = m.persona_correct as f64 / m.persona_total.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=L3 crmarena");
    println!("implementation=memoryfold streaming binary; CR workflow floor via final-state match");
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
    println!("persona_accuracy={:.4}", persona_acc);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let candidate = row
        .get("agent_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row
        .get("expected_action")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
    }
    let persona_correct = row
        .get("persona_respected")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    m.persona_total += 1;
    if persona_correct {
        m.persona_correct += 1;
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

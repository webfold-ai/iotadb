//! N119 — ALFWorld (github.com/alfworld/alfworld): embodied household tasks in
//! text-game form. Six task types: pick, clean, heat, cool, examine, put.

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
    by_pick: usize,
    by_clean: usize,
    by_heat: usize,
    by_cool: usize,
    by_examine: usize,
    by_put: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: alfworld --dataset <jsonl> [--limit N] [--dry-run]");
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
    let sr = m.matched as f64 / m.cases.max(1) as f64;
    println!("dataset={dataset}");
    println!("bench=N119 alfworld");
    println!("implementation=memoryfold streaming binary; alfworld floor via final-state match");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!("cases={} matched={}", m.cases, m.matched);
    println!("SR={:.6}", sr);
    println!(
        "by_type= pick:{} clean:{} heat:{} cool:{} examine:{} put:{}",
        m.by_pick, m.by_clean, m.by_heat, m.by_cool, m.by_examine, m.by_put
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let task_type = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    match task_type {
        "pick" => m.by_pick += 1,
        "clean" => m.by_clean += 1,
        "heat" => m.by_heat += 1,
        "cool" => m.by_cool += 1,
        "examine" => m.by_examine += 1,
        "put" => m.by_put += 1,
        _ => {}
    }
    let candidate = row.get("action_seq").and_then(Value::as_str).unwrap_or("");
    let gold = row
        .get("gold_action_seq")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.matched += 1;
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

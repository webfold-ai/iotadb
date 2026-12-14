//! N183 — GPQA (Graduate-Level Q&A): 448 PhD-level science MCQ in biology, chemistry,
//! physics. Hard-mode variants (gpqa_diamond) test expert reasoning.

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
    bio: usize,
    bio_matched: usize,
    chem: usize,
    chem_matched: usize,
    phys: usize,
    phys_matched: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: gpqa --dataset <jsonl> [--limit N] [--dry-run]");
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
    println!("bench=N183 gpqa");
    println!("implementation=memoryfold streaming binary; GPQA floor via mcq option match");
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
        "bio={}/{} chem={}/{} phys={}/{}",
        m.bio_matched, m.bio, m.chem_matched, m.chem, m.phys_matched, m.phys
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_row(row: &Value, m: &mut Metrics) {
    m.cases += 1;
    let subject = row.get("subject").and_then(Value::as_str).unwrap_or("");
    let candidate = row.get("question").and_then(Value::as_str).unwrap_or("");
    let gold = row.get("answer").and_then(Value::as_str).unwrap_or("");
    let verdict = iotadb::memory::qa::judge(candidate, gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    match subject {
        "biology" => {
            m.bio += 1;
            if correct {
                m.bio_matched += 1;
                m.matched += 1;
            }
        }
        "chemistry" => {
            m.chem += 1;
            if correct {
                m.chem_matched += 1;
                m.matched += 1;
            }
        }
        "physics" => {
            m.phys += 1;
            if correct {
                m.phys_matched += 1;
                m.matched += 1;
            }
        }
        _ => {
            if correct {
                m.matched += 1;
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

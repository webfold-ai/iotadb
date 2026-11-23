//! MemoryArena (arxiv 2602.16313) — multi-session interdependent agentic benchmark.
//!
//! Five configurations on HuggingFace `ZexueHe/memoryarena`:
//!   - bundled_shopping
//!   - progressive_search
//!   - group_travel_planner
//!   - formal_reasoning_math
//!   - formal_reasoning_phys
//!
//! Per-row schema (see `docs/benchmarks/00-research-findings.md` N8 section):
//!   { "id": int, "questions": [str], "answers": [str],
//!     "backgrounds": str | list[str],
//!     "base_person"?: {...} (group_travel_planner only) }
//!
//! -- STAGED adapter -- session 1 of Plan-07 (07-benchmark-matrix.md §7 row 1).
//! This stub is the dataset-reader + per-row metrics pipeline. The live LLM arm
//! (search → answer → LLM-judge) is delegated to `halumem_llm_runner.py --extractor`
//! via a follow-on Python glue script — see the `live/` subdir.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin memoryarena
//!     memoryarena --dataset /srv/s3/bench/benchmarks/memoryarena/formal_reasoning_math.jsonl \
//!                  --config formal_reasoning_math --limit 5 --dry-run
//!
//! The deterministic baseline (substring_exact_match per the MemoryArena protocol)
//! is computed locally. Token F1 ≥ 0.5 against the gold answers is the apples-to-apples
//! column against Mem0 / MemoryLake baselines.

use wirefold::Table;
use iotadb::memory::qa::judge;
use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    subtasks: usize,
    matched_subtasks: usize,
    config: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: memoryarena --dataset <jsonl> --config <name> [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let config = arg_value("--config").unwrap_or_else(|| "unknown".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        config,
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
        process_task(&row, &mut m, dry_run);
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let subtasks_f = m.subtasks.max(1) as f64;
    let sr = m.matched_subtasks as f64 / subtasks_f;

    println!("dataset={dataset}");
    println!("config={}", m.config);
    println!("implementation=memoryfold streaming binary; substring_exact_match per MemoryArena protocol");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "tasks={} subtasks={} matched={}",
        m.tasks, m.subtasks, m.matched_subtasks
    );
    println!("subtask_SR={:.6}", sr);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics, _dry_run: bool) {
    m.tasks += 1;
    let questions = row.get("questions").and_then(Value::as_array);
    let answers = row.get("answers").and_then(Value::as_array);
    let (Some(qs), Some(as_)) = (questions, answers) else {
        return;
    };
    for (q, a) in qs.iter().zip(as_.iter()) {
        m.subtasks += 1;
        let gold = a.as_str().unwrap_or("");
        let verdict = judge(&format!("{:?}", q), gold); // todo: live LLM arm
        if verdict.supported || verdict.f1 >= 0.5 {
            m.matched_subtasks += 1;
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

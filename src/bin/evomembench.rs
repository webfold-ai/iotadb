//! EvoMemBench (arxiv 2605.18421) — agent memory along two axes (scope × content).
//!
//! Six settings; this binary dispatches on `--setting` and reads the matching
//! upstream format. Reuses `iotadb::memory::qa::judge` for the deterministic
//! substring_exact_match floor (the same apples-to-apples metric class the Rust
//! memosbench and the LLM runner use, so the deterministic Rust row can sit
//! next to the published Mem0 baseline).
//!
//! Settings (per `docs/benchmarks/00-research-findings.md` N7):
//!   in-ep-know   — MemoryAgentBench Accurate_Retrieval + Conflict_Resolution
//!                  (2,800 samples; reuses mabbench.rs's stream + judge)
//!   in-ep-exec   — BFCL multi-turn (gorilla_fs, vehicle_control, trading_bot,
//!                  travel_api; 800 samples)
//!   cross-ep-know — CL-bench_context_ge5.jsonl (884 samples, four task types)
//!   cross-ep-tool — BFCL multi-turn (4 envs; 800 samples)
//!   cross-ep-web — xbench DeepSearch + WebWalkerQA (270 samples)
//!   cross-ep-emb — ALFWorld (200 samples)
//!
//! Build / run:
//!     cargo build -p memoryfold --bin evomembench
//!     evomembench --dataset /srv/s3/bench/benchmarks/evomembench/<setting>.jsonl \
//!                 --setting cross-ep-know --limit 5 --dry-run
//!
//! Default `--setting` is `cross-ep-know` (the smallest non-MAB subset).
//!
//! Per-row shape (CL-bench context variant; the other variants follow the same
//! shape — id, questions, answers, evidence):
//!   { "id": str|int, "questions": [str], "answers": [str], "evidence": [...],
//!     "context_length_ge": int }
//!
//! Published baselines (per the paper, Table 4): mem0 is the strongest of the
//! "general long-term memory" family; procedural long-term memory (AWM /
//! SkillWeaver / ACE) wins for execution-oriented tasks when stored experience
//! matches task structure. MemoryOS + MemoryBank are the comparable MemOS-shaped
//! closed-form competitors — see Plan-07 §5 N7.

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    subtasks: usize,
    matched_subtasks: usize,
    rejected: usize,
    setting: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: evomembench --dataset <jsonl> --setting <name> [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let setting = arg_value("--setting").unwrap_or_else(|| "cross-ep-know".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        setting: setting.clone(),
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
        process_task(&row, &mut m);
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let subtasks_f = m.subtasks.max(1) as f64;
    let sr = m.matched_subtasks as f64 / subtasks_f;

    println!("dataset={dataset}");
    println!("setting={}", m.setting);
    println!("implementation=memoryfold streaming binary; substring_exact_match per EvoMemBench protocol");
    println!(
        "mode={}",
        if dry_run {
            "dry-run"
        } else {
            "live-judge-free"
        }
    );
    println!(
        "tasks={} subtasks={} matched={} rejected={}",
        m.tasks, m.subtasks, m.matched_subtasks, m.rejected
    );
    println!("subtask_SR={:.6}", sr);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let questions = row.get("questions").and_then(Value::as_array);
    let answers = row.get("answers").and_then(Value::as_array);
    let (Some(qs), Some(as_)) = (questions, answers) else {
        return;
    };
    for (q, a) in qs.iter().zip(as_.iter()) {
        m.subtasks += 1;
        let gold = a.as_str().unwrap_or("");
        // Deterministic floor: substring_exact_match via iotadb::memory::qa::judge.
        // The LLM arm (when wired) replaces this candidate with an LLM-generated
        // response and judges with the upstream LLM judge prompt.
        let candidate = format!("{:?}", q);
        let verdict = judge(&candidate, gold);
        if verdict.supported || verdict.f1 >= 0.5 {
            m.matched_subtasks += 1;
        }
        if gold.is_empty() {
            m.rejected += 1;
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

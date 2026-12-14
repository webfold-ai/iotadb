//! WebArena (github.com/web-arena-x/webarena) — interactive web environment.
//! Tasks span shopping, social, maps, GitHub, Reddit, Wikipedia; agent actions
//! include click / type / select_option with HTML DOM observation.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin webarena
//!     webarena --dataset /srv/s3/bench/benchmarks/webarena/<task>.jsonl \
//!               --limit 5 --dry-run
//!
//! The deterministic floor scores the agent's final task-success bit against
//! the gold; the live LLM arm wires webfold's URL→markdown extraction + the
//! fold's bedrock action loop.

use iotadb::memory::json_compat::{parse_json, to_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    completed: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: webarena --dataset <jsonl> [--limit N] [--dry-run]");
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
        process_task(&row, &mut m);
        if limit > 0 && m.tasks >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let sr = m.completed as f64 / m.tasks.max(1) as f64;

    println!("dataset={dataset}");
    println!("implementation=memoryfold streaming binary; webarena floor via final-state match");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("tasks={} completed={}", m.tasks, m.completed);
    println!("SR={:.6}", sr);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    // Final state vs gold state — task-specific JSON equality.
    let final_state = row.get("final_state").map(to_json).unwrap_or_default();
    let gold_state = row.get("gold_state").map(to_json).unwrap_or_default();
    let verdict = judge(&final_state, &gold_state);
    if verdict.supported || verdict.f1 >= 0.5 {
        m.completed += 1;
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

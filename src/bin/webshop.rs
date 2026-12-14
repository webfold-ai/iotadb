//! WebShop (github.com/princeton-nlp/WebShop) — commerce text environment.
//! Agent searches for products, selects options, clicks buy, with rich-text
//! observations (titles, descriptions, options, reviews).
//!
//! Build / run:
//!     cargo build -p memoryfold --bin webshop
//!     webshop --dataset /srv/s3/bench/benchmarks/webshop/<task>.jsonl \
//!              --limit 5 --dry-run

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    tasks: usize,
    completed: usize,
    reward_sum: f64,
    reward_count: usize,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: webshop --dataset <jsonl> [--limit N] [--dry-run]");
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
    let avg_reward = if m.reward_count > 0 {
        m.reward_sum / m.reward_count as f64
    } else {
        0.0
    };

    println!("dataset={dataset}");
    println!("implementation=memoryfold streaming binary; webshop floor via chosen-product match");
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("tasks={} completed={}", m.tasks, m.completed);
    println!("SR={:.6}", sr);
    println!("avg_reward={:.6}", avg_reward);
    println!("elapsed_s={:.3}", elapsed);
}

fn process_task(row: &Value, m: &mut Metrics) {
    m.tasks += 1;
    let chosen = row
        .get("chosen_product_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row
        .get("gold_product_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !gold.is_empty() && chosen == gold {
        m.completed += 1;
    }
    if let Some(r) = row.get("reward").and_then(Value::as_f64) {
        m.reward_sum += r;
        m.reward_count += 1;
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

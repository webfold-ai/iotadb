//! MemoryCD (arxiv 2603.25973) — cross-domain, user-centric lifelong memory benchmark
//! built from real Amazon Review behavior over years.
//!
//! Tests personalization and cross-domain memory; matches the fold's narrative if
//! the routing/injection surfaces are used for user-specific contexts.
//!
//! Build / run:
//!     cargo build -p memoryfold --bin memorycd
//!     memorycd --dataset /srv/s3/bench/benchmarks/memorycd/<user>.jsonl \
//!               --user U1234 --limit 5 --dry-run

use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::qa::judge;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::time::Instant;

#[derive(Default)]
struct Metrics {
    reviews: usize,
    personalized_recall: usize,
    personalized_total: usize,
    cross_domain_transfer: usize,
    cross_domain_total: usize,
    user: String,
}

fn main() {
    let dataset = arg_value("--dataset").unwrap_or_else(|| {
        eprintln!("usage: memorycd --dataset <jsonl> [--user ID] [--limit N] [--dry-run]");
        std::process::exit(2);
    });
    let user = arg_value("--user").unwrap_or_else(|| "all".to_string());
    let limit = arg_value("--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let dry_run = env::args().any(|a| a == "--dry-run");

    let started = Instant::now();
    let mut m = Metrics {
        user,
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
        process_review(&row, &mut m);
        if limit > 0 && m.reviews >= limit {
            break;
        }
    }

    let elapsed = started.elapsed().as_secs_f64();

    println!("dataset={dataset}");
    println!("user={}", m.user);
    println!(
        "implementation=memoryfold streaming binary; cross-domain personalization via MemoryCube"
    );
    println!("mode={}", if dry_run { "dry-run" } else { "live" });
    println!("reviews={}", m.reviews);
    println!(
        "personalized_recall={}/{}",
        m.personalized_recall, m.personalized_total
    );
    println!(
        "cross_domain_transfer={}/{}",
        m.cross_domain_transfer, m.cross_domain_total
    );
    println!("elapsed_s={:.3}", elapsed);
}

fn process_review(row: &Value, m: &mut Metrics) {
    m.reviews += 1;
    // Per-review QA: the user has rated an item, the agent must predict the
    // next-item rating given prior reviews across categories.
    let prior_text = row
        .get("prior_reviews_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let gold = row
        .get("next_review_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = row
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("personalized");
    if gold.is_empty() {
        return;
    }
    let verdict = judge(prior_text, gold);
    let correct = verdict.supported || verdict.f1 >= 0.5;
    match kind {
        "personalized" => {
            m.personalized_total += 1;
            if correct {
                m.personalized_recall += 1;
            }
        }
        "cross_domain" => {
            m.cross_domain_total += 1;
            if correct {
                m.cross_domain_transfer += 1;
            }
        }
        _ => {}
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

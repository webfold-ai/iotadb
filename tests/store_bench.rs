//! Store benchmark: `DurableStore::open()` and `DurableStore::append()` at 1k / 10k / 100k events.
//!
//! Compares the new path (iotadb-log-backed `DurableStore` after the g3 integration) against the
//! OLD path (a `BaselineKvlog` that mirrors the pre-integration `DurableStore`'s on-disk format
//! and recovery: append `S\t{k}\t{v}\n`, open by reading the whole file as a `String` and folding
//! into a `BTreeMap`).
//!
//! **SYNTHETIC**: every payload is a deterministic counter. The dataset is not a real workflow.
//!
//! **Three runs per measurement**, mean + spread.
//!
//! Run with `cargo test --release -p iotadb --test store_bench -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use iotadb::workflow::replay::{Event, EventType};
use iotadb::workflow::store::DurableStore;

/// Build a scratch file path inside the crate's `.scratch/` (per task rule: writes stay in worktree).
fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).ok();
    p.push(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// Deterministic 128-byte synthetic payload (matches `iotadb-log/src/bench.rs::synth_payload`).
fn synth_payload(i: u64) -> [u8; 128] {
    let mut out = [0u8; 128];
    let mut k = 0;
    while k < 128 {
        out[k] = ((i.wrapping_mul(2654435761) >> (k % 8)) & 0xFF) as u8;
        k += 1;
    }
    out
}

/// Pre-integration `DurableStore`'s on-disk shape: a `S\t{k}\t{v}\n` line per record, opened by
/// reading the whole file into a `BTreeMap`. Mirrors the old `src/workflow/store.rs` logic.
struct BaselineKvlog {
    path: PathBuf,
}

impl BaselineKvlog {
    fn open(path: &std::path::Path) -> Self {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        Self {
            path: path.to_path_buf(),
        }
    }

    fn set(&self, k: &str, v: &str) -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "S\t{k}\t{v}")?;
        Ok(())
    }

    /// Mirrors the old `DurableStore::open`: read whole file, split on `\n`, fold into a map.
    fn open_replay(path: &std::path::Path) -> Result<usize, std::io::Error> {
        let mut f = File::open(path)?;
        let mut txt = String::new();
        f.read_to_string(&mut txt)?;
        let mut recs: Vec<&str> = txt.split('\n').collect();
        if !txt.ends_with('\n') {
            recs.pop(); // torn trailing record — drop
        } else {
            recs.pop();
        }
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for line in recs {
            let mut f = line.split('\t');
            if let (Some(tag), Some(k), Some(v)) = (f.next(), f.next(), f.next()) {
                if tag == "S" {
                    let rest: Vec<&str> = std::iter::once(v).chain(f).collect();
                    map.insert(k.to_string(), rest.join("\t"));
                }
            }
        }
        Ok(map.len())
    }
}

/// Drive `n` event records into a store, dropping it (so the next open() reads from disk).
fn seed_new(n: u64, path: &PathBuf) {
    let mut s = DurableStore::open(path).expect("open new");
    let mut i: u64 = 0;
    while i < n {
        let ev = Event::new(i as i64 + 1, EventType::WorkflowExecutionStarted);
        s.append("wf-1", ev).expect("seed append");
        i += 1;
    }
    drop(s);
}

/// Drive `n` records into the legacy kvlog (no fsync, no CRC — mirrors the pre-integration path).
fn seed_old(n: u64, path: &Path) {
    let kv = BaselineKvlog::open(path);
    let mut i: u64 = 0;
    while i < n {
        let payload = synth_payload(i);
        let v: String = payload.iter().map(|b| format!("{b:02x}")).collect();
        let k = format!("wf-1:{}", i + 1);
        kv.set(&k, &v).expect("seed old");
        i += 1;
    }
}

fn mean_spread_ms(runs_ms: &[f64]) -> (f64, f64) {
    let n = runs_ms.len() as f64;
    let mean = runs_ms.iter().copied().sum::<f64>() / n;
    let mut min_v = f64::INFINITY;
    let mut max_v = 0f64;
    for &v in runs_ms {
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
    }
    (mean, max_v - min_v)
}

// ─── open() bench ──────────────────────────────────────────────────────────────

#[test]
#[ignore]
fn bench_open_new_vs_old() {
    println!("\n=== bench_open_new_vs_old (SYNTHETIC, 3 runs each, release) ===");
    println!(
        "{:>8} | {:>22} | {:>10} | {:>10} | {:>14}",
        "n", "label", "mean_ms", "spread_ms", "records/sec"
    );
    for &n in &[1_000u64, 10_000, 100_000] {
        // --- NEW PATH ---
        let new_path = scratch(&format!("bench_open_new_{n}.kvlog"));
        seed_new(n, &new_path);

        let mut new_runs = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            let _s = DurableStore::open(&new_path).expect("open new");
            new_runs.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let (new_mean, new_spread) = mean_spread_ms(&new_runs);
        println!(
            "{:>8} | {:>22} | {:>10.3} | {:>10.3} | {:>14.0}",
            n,
            "NEW:iotadb-log open()",
            new_mean,
            new_spread,
            n as f64 / (new_mean / 1000.0),
        );
        let _ = std::fs::remove_file(&new_path);

        // --- OLD PATH ---
        let old_path = scratch(&format!("bench_open_old_{n}.kvlog"));
        seed_old(n, &old_path);

        let mut old_runs = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            let _ = BaselineKvlog::open_replay(&old_path).expect("open old");
            old_runs.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let (old_mean, old_spread) = mean_spread_ms(&old_runs);
        println!(
            "{:>8} | {:>22} | {:>10.3} | {:>10.3} | {:>14.0}",
            n,
            "BASELINE:kvlog open()",
            old_mean,
            old_spread,
            n as f64 / (old_mean / 1000.0),
        );
        let _ = std::fs::remove_file(&old_path);
    }
}

// ─── append() throughput bench ─────────────────────────────────────────────────

#[test]
#[ignore]
fn bench_append_new_vs_old() {
    println!("\n=== bench_append_new_vs_old (SYNTHETIC, 3 runs each, release) ===");
    println!(
        "{:>8} | {:>22} | {:>14} | {:>14}",
        "n", "label", "mean_records/sec", "spread_records/sec"
    );
    for &n in &[1_000u64, 10_000, 100_000] {
        // --- NEW PATH ---
        let new_path = scratch(&format!("bench_append_new_{n}.kvlog"));
        let mut new_runs = Vec::new();
        for _ in 0..3 {
            let _ = std::fs::remove_file(&new_path);
            let start = Instant::now();
            let mut s = DurableStore::open(&new_path).expect("open new");
            let mut i: u64 = 0;
            while i < n {
                let ev = Event::new(i as i64 + 1, EventType::WorkflowExecutionStarted);
                s.append("wf-1", ev).expect("append new");
                i += 1;
            }
            new_runs.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let (new_mean, new_spread) = mean_spread_ms(&new_runs);
        let new_rec_per_sec_mean = n as f64 / (new_mean / 1000.0);
        let new_rec_per_sec_spread =
            (n as f64 / ((new_mean - new_spread) / 1000.0)) - new_rec_per_sec_mean;
        println!(
            "{:>8} | {:>22} | {:>14.0} | {:>14.0}",
            n, "NEW:iotadb-log append", new_rec_per_sec_mean, new_rec_per_sec_spread,
        );
        let _ = std::fs::remove_file(&new_path);

        // --- OLD PATH ---
        let old_path = scratch(&format!("bench_append_old_{n}.kvlog"));
        let kv = BaselineKvlog::open(&old_path);
        let mut old_runs = Vec::new();
        for _ in 0..3 {
            let _ = std::fs::remove_file(&old_path);
            let start = Instant::now();
            let mut i: u64 = 0;
            while i < n {
                let payload = synth_payload(i);
                let v: String = payload.iter().map(|b| format!("{b:02x}")).collect();
                let k = format!("wf-1:{}", i + 1);
                kv.set(&k, &v).expect("append old");
                i += 1;
            }
            old_runs.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let (old_mean, old_spread) = mean_spread_ms(&old_runs);
        let old_rec_per_sec_mean = n as f64 / (old_mean / 1000.0);
        let old_rec_per_sec_spread =
            (n as f64 / ((old_mean - old_spread) / 1000.0)) - old_rec_per_sec_mean;
        println!(
            "{:>8} | {:>22} | {:>14.0} | {:>14.0}",
            n, "BASELINE:kvlog append", old_rec_per_sec_mean, old_rec_per_sec_spread,
        );
        let _ = std::fs::remove_file(&old_path);
    }
}

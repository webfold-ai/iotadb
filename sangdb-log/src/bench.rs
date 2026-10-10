//! Benchmarks and the existing-kvlog BASELINE.
//!
//! **Two speed families**, three columns each (quality, speed, baseline):
//! 1. **Throughput**: append 100 000 × 128-byte records under each `FsyncPolicy`.
//!    Reported as records/sec, mean of 3 runs.
//! 2. **Read latency**: `read_from(0)` end-to-end for the same workload under
//!    each policy, plus the existing-kvlog write-path as baseline.
//! 3. **Open() time** vs ledger size: kvlog (whole-file replay) vs sangdb-log
//!    (tail from checkpoint). Measured by opening logs of 1k, 10k, 100k
//!    records.
//!
//! **SYNTHETIC**: every byte pattern here is a deterministic counter; the
//! dataset is not a real workload.

use crate::policy::FsyncPolicy;
use crate::writer::{FaultyWriter, FileWriter, Writer};
use crate::Log as SdbLog;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

fn scratch_path(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    let _ = std::fs::create_dir_all(&p);
    p.push(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// Synthetic payload: deterministic 128-byte pattern.
fn synth_payload(i: u64) -> [u8; 128] {
    let mut out = [0u8; 128];
    let mut k = 0;
    while k < 128 {
        out[k] = ((i.wrapping_mul(2654435761) >> (k % 8)) & 0xFF) as u8;
        k += 1;
    }
    out
}

// ─── existing-kvlog BASELINE ─────────────────────────────────────────────────────
//
// The 20-line write path from kleis `kvlog.rs` (and the same shape in
// sangdb's `workflow/store.rs`), copied verbatim for a fair baseline
// measurement on the same input. `kvlog_open_then_append_n` is the equivalent
// of "open an existing `.kvlog`, append N records of `S\t{k}\t{v}\n`, then
// close". It does NO fsync.

struct BaselineKvlog {
    path: PathBuf,
}

impl BaselineKvlog {
    fn open(path: &std::path::Path) -> Self {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        Self { path: path.to_path_buf() }
    }

    /// Mirrors kleis::kvlog::Kvlog::set: write `S\t{k}\t{v}\n` to the file.
    fn set(&self, k: &str, v: &str) -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(f, "S\t{k}\t{v}")?;
        Ok(())
    }

    /// Mirrors kleis::kvlog::Kvlog::open: read the whole file into a String,
    /// split on `\n`, fold `S`/`D` into a `BTreeMap`. This is the whole-file
    /// replay.
    fn open_replay(path: &std::path::Path) -> Result<usize, std::io::Error> {
        use std::fs::File;
        use std::io::Read;
        let mut f = File::open(path)?;
        let mut txt = String::new();
        f.read_to_string(&mut txt)?;
        let mut recs: Vec<&str> = txt.split('\n').collect();
        recs.pop();
        let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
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

// ─── Throughput bench ─────────────────────────────────────────────────────────

#[test]
#[ignore]
fn bench_append_throughput_every_record() {
    bench_append_throughput(FsyncPolicy::EveryRecord, "every_record");
}

#[test]
#[ignore]
fn bench_append_throughput_group_commit() {
    bench_append_throughput(
        FsyncPolicy::GroupCommit { max_records: 256, max_bytes: 1024 * 1024 },
        "group_commit",
    );
}

#[test]
#[ignore]
fn bench_append_throughput_manual() {
    bench_append_throughput(FsyncPolicy::Manual, "manual");
}

#[test]
#[ignore]
fn bench_append_throughput_baseline_kvlog() {
    let path = scratch_path("bench_baseline.kvlog");
    let kv = BaselineKvlog::open(&path);
    // Three runs.
    let mut runs: Vec<f64> = Vec::new();
    let n = 100_000u64;
    for _ in 0..3 {
        let _ = std::fs::remove_file(&path);
        let start = Instant::now();
        let mut i: u64 = 0;
        while i < n {
            let payload = synth_payload(i);
            // 32-byte key (decimal u64), 128-byte value as hex-ish chars.
            let k = format!("k{i:010}");
            let v: String = payload.iter().map(|b| format!("{b:02x}")).collect();
            kv.set(&k, &v).unwrap();
            i += 1;
        }
        let dt = start.elapsed();
        let recs_per_sec = n as f64 / dt.as_secs_f64();
        runs.push(recs_per_sec);
    }
    print_bench_row("BASELINE:kvlog (no fsync)", "sangdb-log", "append throughput 100k×128B", &runs);
    let _ = std::fs::remove_file(&path);
}

fn bench_append_throughput(policy: FsyncPolicy, label: &str) {
    let path = scratch_path(&format!("bench_{label}.log"));
    let mut runs: Vec<f64> = Vec::new();
    let n = 100_000u64;
    for _ in 0..3 {
        let _ = std::fs::remove_file(&path);
        let w = FileWriter::open_append(&path).unwrap();
        let (mut log, _) = SdbLog::open(w, path.clone(), policy).unwrap();
        let start = Instant::now();
        let mut i: u64 = 0;
        while i < n {
            let payload = synth_payload(i);
            log.append(&payload).unwrap();
            i += 1;
        }
        log.sync().ok();
        let dt = start.elapsed();
        let recs_per_sec = n as f64 / dt.as_secs_f64();
        runs.push(recs_per_sec);
    }
    print_bench_row(&format!("sangdb-log:{label}"), "100k×128B appends", "records/sec", &runs);
    let _ = std::fs::remove_file(&path);
}

// ─── Read-from latency bench ──────────────────────────────────────────────────

#[test]
#[ignore]
fn bench_read_from_latency_every_record() {
    bench_read_from(FsyncPolicy::EveryRecord, "every_record");
}

#[test]
#[ignore]
fn bench_read_from_latency_group_commit() {
    bench_read_from(
        FsyncPolicy::GroupCommit { max_records: 256, max_bytes: 1024 * 1024 },
        "group_commit",
    );
}

#[test]
#[ignore]
fn bench_read_from_latency_manual() {
    bench_read_from(FsyncPolicy::Manual, "manual");
}

fn bench_read_from(policy: FsyncPolicy, label: &str) {
    let path = scratch_path(&format!("bench_read_{label}.log"));
    let _ = std::fs::remove_file(&path);
    let w = FileWriter::open_append(&path).unwrap();
    let (mut log, _) = SdbLog::open(w, path.clone(), policy).unwrap();
    let n = 100_000u64;
    let mut i: u64 = 0;
    while i < n {
        let payload = synth_payload(i);
        log.append(&payload).unwrap();
        i += 1;
    }
    log.sync().ok();
    drop(log);

    let mut runs_ms: Vec<f64> = Vec::new();
    for _ in 0..3 {
        let w = FileWriter::open_append(&path).unwrap();
        let (log, _) = SdbLog::open(w, path.clone(), policy).unwrap();
        let start = Instant::now();
        let mut count: u64 = 0;
        for r in log.read_from(0) {
            let _ = r.unwrap();
            count += 1;
        }
        let dt = start.elapsed();
        assert_eq!(count, n);
        runs_ms.push(dt.as_secs_f64() * 1000.0);
    }
    print_bench_row(&format!("sangdb-log:{label}"), "read_from(0) over 100k×128B", "ms", &runs_ms);
    let _ = std::fs::remove_file(&path);
}

// ─── Open() time vs ledger size ───────────────────────────────────────────────

#[test]
#[ignore]
fn bench_open_time_vs_ledger_size() {
    for &n in &[1_000u64, 10_000, 100_000] {
        // --- sangdb-log ---
        let path = scratch_path(&format!("open_sdb_{n}.log"));
        let _ = std::fs::remove_file(&path);
        let w = FileWriter::open_append(&path).unwrap();
        let (mut log, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        let mut i: u64 = 0;
        while i < n {
            log.append(&synth_payload(i)).unwrap();
            i += 1;
        }
        log.sync().ok();
        let checkpoint = log.end_offset();
        drop(log);

        // Two scenarios for sangdb-log: (a) cold open (scan from offset 0),
        // (b) hot open (tail from checkpoint). Cold is the default `open` and
        // validates every frame's CRC — slower but reads every byte. Hot
        // skips the 0..checkpoint scan (the bytes were already validated on
        // a prior open) and re-validates only the post-checkpoint tail.
        let mut sdb_cold = Vec::new();
        let mut sdb_hot = Vec::new();
        for _ in 0..3 {
            let w = FileWriter::open_append(&path).unwrap();
            let start = Instant::now();
            let (_log2, _rep) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            sdb_cold.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        for _ in 0..3 {
            let w = FileWriter::open_append(&path).unwrap();
            let start = Instant::now();
            let (_log2, _rep) =
                SdbLog::open_at(w, path.clone(), FsyncPolicy::Manual, checkpoint).unwrap();
            sdb_hot.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        print_bench_row(
            &format!("sangdb-log open() COLD n={n}"),
            "scan from offset 0",
            "ms",
            &sdb_cold,
        );
        print_bench_row(
            &format!("sangdb-log open() HOT n={n}"),
            "tail from checkpoint (TruncateTorn)",
            "ms",
            &sdb_hot,
        );
        let _ = std::fs::remove_file(&path);

        // --- kvlog BASELINE ---
        let kvpath = scratch_path(&format!("open_kv_{n}.kvlog"));
        let _ = std::fs::remove_file(&kvpath);
        let kv = BaselineKvlog::open(&kvpath);
        let mut i: u64 = 0;
        while i < n {
            let payload = synth_payload(i);
            let k = format!("k{i:010}");
            let v: String = payload.iter().map(|b| format!("{b:02x}")).collect();
            kv.set(&k, &v).unwrap();
            i += 1;
        }

        let mut kv_runs = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            let _ = BaselineKvlog::open_replay(&kvpath).unwrap();
            kv_runs.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        print_bench_row(
            &format!("BASELINE:kvlog open() n={n}"),
            "whole-file replay",
            "ms",
            &kv_runs,
        );
        let _ = std::fs::remove_file(&kvpath);
    }
}

fn count_records_parseable(buf: &[u8]) -> u32 {
    use crate::frame::HEADER_LEN;
    use crate::crc32;
    let mut pos: usize = 0;
    let mut n: u32 = 0;
    loop {
        if pos + HEADER_LEN > buf.len() {
            break;
        }
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let need = HEADER_LEN + len;
        if need > buf.len() - pos {
            break;
        }
        let payload = &buf[pos + HEADER_LEN..pos + need];
        let got = crc32::crc32(payload);
        let expected = u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        if got != expected {
            break;
        }
        n += 1;
        pos += need;
    }
    n
}

fn print_bench_row(label: &str, what: &str, unit: &str, runs_ms: &[f64]) {
    let n = runs_ms.len() as f64;
    let mean = runs_ms.iter().copied().sum::<f64>() / n;
    let mut min_v = f64::INFINITY;
    let mut max_v = 0f64;
    for &v in runs_ms {
        if v < min_v { min_v = v; }
        if v > max_v { max_v = v; }
    }
    let spread = max_v - min_v;
    println!(
        "BENCH SYNTH {label} | {what} | {unit}: mean={mean:.3} min={min_v:.3} max={max_v:.3} spread={spread:.3} runs={n} per_run={:?}",
        runs_ms
    );
}

// ─── SYNTHETIC data flow: the in-memory FaultyWriter throughput ───────────────

#[test]
fn synth_in_memory_throughput_smoke() {
    // A non-`#[ignore]`d smoke check so the bench harness has at least one
    // passing data point. SYNTHETIC label.
    let mut w = FaultyWriter::new();
    let n = 10_000u32;
    let start = Instant::now();
    let mut i: u32 = 0;
    while i < n {
        let bytes = crate::frame::build_record(0, &synth_payload(i as u64)).encode();
        w.write(&bytes).unwrap();
        w.sync().unwrap();
        i += 1;
    }
    let dt = start.elapsed();
    let recs_per_sec = n as f64 / dt.as_secs_f64();
    println!(
        "BENCH SYNTH sangdb-log:in-memory (EveryRecord) | 10k×128B appends | records/sec: {recs_per_sec:.0}"
    );
    // Sanity: every record survived (n records in committed buffer).
    let n_seen = count_records_parseable(&w.committed);
    assert_eq!(n_seen, 10_000);
}
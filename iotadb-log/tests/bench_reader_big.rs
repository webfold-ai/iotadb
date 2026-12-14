//! Recovery speed of `ChunkedFileReader` (SYNTHETIC logs; `#[ignore]`d, run with
//! `cargo test --release -p iotadb-log --test bench_reader_big -- --ignored --nocapture`).
//!
//! Cold recovery = `Log::open` over an existing file (one `ChunkedFileReader` walk,
//! every frame CRC-checked). Warm page cache, best of 7 opens, MB/s of file bytes.
//! The same file is run before (main's reader) and after (this change); the sizes
//! below 64 KiB are the baseline-comparable ones. Frames above the old buffer have
//! no "before" (main truncates them away), so they print `before = n/a (data loss)`.

use iotadb_log::{FileWriter, FsyncPolicy, Log};
use std::path::PathBuf;
use std::time::Instant;

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).unwrap();
    p.push(name);
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(iotadb_log::checkpoint::checkpoint_path(&p));
    p
}

fn run(label: &str, payload_len: usize, total_bytes: usize) {
    let path = scratch(&format!("bench_reader_{payload_len}.log"));
    let n = (total_bytes / (payload_len + 8)).max(1);
    let payload: Vec<u8> = (0..payload_len)
        .map(|i| (i as u8).wrapping_mul(131))
        .collect();
    {
        let w = FileWriter::open_append(&path).unwrap();
        let (mut log, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        for _ in 0..n {
            log.append(&payload).unwrap();
        }
        log.sync().unwrap();
    }
    let file_len = std::fs::metadata(&path).unwrap().len();
    let mut best = f64::MAX;
    let mut kept = 0u64;
    for _ in 0..7 {
        let w = FileWriter::open_append(&path).unwrap();
        let t = Instant::now();
        let (log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        let dt = t.elapsed().as_secs_f64();
        kept = rep.valid_bytes;
        drop(log);
        if kept != file_len {
            // main's reader: the log was truncated by the first open; stop timing.
            println!(
                "BENCH reader {label:>10} payload={payload_len:>8} records={n:>6}: kept {kept}/{file_len} bytes -> before = n/a (data loss)"
            );
            let _ = std::fs::remove_file(&path);
            return;
        }
        best = best.min(dt);
    }
    let mbps = file_len as f64 / 1e6 / best;
    println!(
        "BENCH reader {label:>10} payload={payload_len:>8} records={n:>6} file={:>6.1} MB best={:>8.3} ms {:>8.1} MB/s (kept {kept}/{file_len}) SYNTHETIC",
        file_len as f64 / 1e6,
        best * 1e3,
        mbps
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(iotadb_log::checkpoint::checkpoint_path(&path));
}

#[test]
#[ignore]
fn bench_cold_recovery_by_record_size() {
    run("tiny", 128, 64 << 20);
    run("4KiB", 4 * 1024, 64 << 20);
    run("32KiB", 32 * 1024, 64 << 20);
    run("60KiB", 60 * 1024, 64 << 20);
    // above the old 64 KiB buffer: no baseline on main (it truncates these away)
    run("64KiB", 64 * 1024, 64 << 20);
    run("256KiB", 256 * 1024, 64 << 20);
    run("1MiB", 1024 * 1024, 64 << 20);
}

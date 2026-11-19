//! Snapshot write latency, before vs after G16 — SYNTHETIC data, `#[ignore]`d; run with
//! `cargo test --release --test snapshot_bench -- --ignored --nocapture`.
//!
//! Columns, per file size:
//!   * **baseline** — the old `write_atomic` / `save_to` sequence, inlined here and labelled so:
//!     write a temp file, rename it. No `fsync` of the file or of the directory, so it returns
//!     once the bytes are in the page cache and is NOT crash-safe.
//!   * **durable** — `write_file_durable`: temp file, `fsync`, rename, `fsync` of the directory.
//!   * **quality** — the file read back equals the bytes written (asserted on every run, both
//!     variants). Crash safety is the other quality column, and it is not measurable here: it is
//!     what `tests/snapshot_durability.rs` proves on a crash model, not on this machine.
//!
//! The two variants run interleaved in one process, 3 runs each, order alternated per run. Between
//! measurements the baseline's dirty pages are flushed OUTSIDE the timed region, so the durable
//! number is not charged for writeback the baseline left behind.
//!
//! The honest caveat is the filesystem: on tmpfs `fsync` is free and on an overlay or a
//! network-backed disk it can be far dearer or cheaper than on a local NVMe. The mount the bench
//! wrote to is printed with the numbers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use iotadb::durable_fs::write_file_durable;

const RUNS: usize = 3;
const SIZES: [(usize, &str); 2] = [(1 << 20, "1 MB"), (64 << 20, "64 MB")];

fn dir() -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join("g16-snapshot-bench");
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

/// The pre-G16 sequence, verbatim: write a temp file, rename it over the target.
fn write_atomic_baseline(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Deterministic synthetic bytes (xorshift), so the two variants write identical data.
fn synthetic(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(n);
    out
}

/// The filesystem type and mount point holding `path`, from `/proc/mounts` (longest prefix).
fn mount_of(path: &Path) -> String {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    mounts
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 3 && real.starts_with(f[1]))
                .then(|| (f[1].len(), format!("{} on {}", f[2], f[1])))
        })
        .max_by_key(|(n, _)| *n)
        .map_or_else(|| "unknown".to_string(), |(_, s)| s)
}

fn stats(ms: &[f64]) -> String {
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    let min = ms.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = ms.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    format!("mean {mean:8.2} ms  (min {min:.2} – max {max:.2})")
}

#[test]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
fn snapshot_write_latency_baseline_vs_durable() {
    let d = dir();
    println!(
        "SYNTHETIC data; {RUNS} runs per cell, interleaved; target fs: {}",
        mount_of(&d)
    );
    println!(
        "{:<7} {:<34} {:<34} {:>10}  quality",
        "size", "baseline (no fsync, NOT durable)", "durable (fsync file+dir)", "ratio"
    );
    for (size, label) in SIZES {
        let bytes = synthetic(size);
        let (mut base, mut dur) = (Vec::new(), Vec::new());
        for run in 0..RUNS {
            for variant in if run % 2 == 0 { [0, 1] } else { [1, 0] } {
                let path = d.join(format!("snap-{label}-{run}-{variant}.bin").replace(' ', ""));
                let t = Instant::now();
                if variant == 0 {
                    write_atomic_baseline(&path, &bytes).unwrap();
                    base.push(t.elapsed().as_secs_f64() * 1000.0);
                } else {
                    write_file_durable(&path, &bytes).unwrap();
                    dur.push(t.elapsed().as_secs_f64() * 1000.0);
                }
                // Outside the timed region: flush whatever the baseline left dirty, and check the
                // read-back, so neither variant is billed for the other's writeback.
                std::fs::File::open(&path).unwrap().sync_all().unwrap();
                let back = std::fs::read(&path).unwrap();
                assert!(
                    back == bytes,
                    "read-back differs ({label}, variant {variant})"
                );
                std::fs::remove_file(&path).unwrap();
            }
        }
        let ratio =
            (dur.iter().sum::<f64>() / RUNS as f64) / (base.iter().sum::<f64>() / RUNS as f64);
        println!(
            "{label:<7} {:<34} {:<34} {ratio:>9.2}x  read-back equal ({RUNS}/{RUNS} runs x 2)",
            stats(&base),
            stats(&dur)
        );
    }
    std::io::stdout().flush().ok();
}

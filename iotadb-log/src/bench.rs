//! Benchmarks and the existing-kvlog BASELINE.
//!
//! **Two speed families**, three columns each (quality, speed, baseline):
//! 1. **Throughput**: append 100 000 × 128-byte records under each `FsyncPolicy`.
//!    Reported as records/sec, mean of 3 runs.
//! 2. **Read latency**: `read_from(0)` end-to-end for the same workload under
//!    each policy, plus the existing-kvlog write-path as baseline.
//! 3. **Open() time** vs ledger size: kvlog (whole-file replay) vs iotadb-log
//!    cold recovery (every frame CRC verified, equal work) vs iotadb-log hot
//!    restart (trusted checkpoint, K-tail-verified, different work).
//!
//! **SYNTHETIC**: every byte pattern here is a deterministic counter; the
//! dataset is not a real workload.

use crate::policy::FsyncPolicy;
use crate::writer::{FaultyWriter, FileWriter, Writer};
use crate::Log as SdbLog;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn scratch_path(name: &str) -> PathBuf {
    // Prefer $BOXRUN_WORK (box-run's persistent work dir, never synced back); fall back
    // to the crate's `.scratch` (gitignored) when run outside box-run.
    let mut p = match std::env::var_os("BOXRUN_WORK") {
        Some(w) => PathBuf::from(w),
        None => {
            let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            p.push(".scratch");
            p
        }
    };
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

// ─── EVIDENCE: read-call counts on cold open ───────────────────────────────

/// Walk a log file using the OLD per-record unbuffered pattern (one open +
/// one seek + one read per call), counting every syscall. This is the
/// empirical proof of the cold-open regression. The unbuffered reader
/// re-opens the file on every `read_at` call (this is what the original
/// `FileWriter::read_into` did).
pub struct UnbufferedCounter {
    path: PathBuf,
    pub open_count: u64,
    pub seek_count: u64,
    pub read_count: u64,
    pub read_bytes: u64,
    pub last_read_n: u64,
}

impl UnbufferedCounter {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            open_count: 0,
            seek_count: 0,
            read_count: 0,
            read_bytes: 0,
            last_read_n: 0,
        }
    }

    /// Old pattern: open the file every call, seek, read. This is the
    /// `FileWriter::read_into` shape from commit 5bb97f9.
    pub fn read_at(&mut self, start: u64, out: &mut [u8]) -> std::io::Result<()> {
        self.open_count += 1;
        let mut f = File::open(&self.path)?;
        self.seek_count += 1;
        f.seek(SeekFrom::Start(start))?;
        self.read_count += 1;
        self.read_bytes += out.len() as u64;
        let n = f.read(out)?;
        self.last_read_n = n as u64;
        Ok(())
    }
}

/// Walk a log file using the NEW buffered pattern: one open, sequential
/// reads. This is the shape `replay_into_end_from` will use after the fix.
pub struct BufferedCounter {
    inner: File,
    pub open_count: u64,
    pub seek_count: u64,
    pub read_count: u64,
    pub read_bytes: u64,
    pub last_read_n: u64,
}

impl BufferedCounter {
    pub fn new(path: &Path) -> std::io::Result<Self> {
        let inner = File::open(path)?;
        Ok(Self {
            inner,
            open_count: 1,
            seek_count: 0,
            read_count: 0,
            read_bytes: 0,
            last_read_n: 0,
        })
    }

    /// New pattern: keep one file handle, seek ONCE at start, then issue
    /// only `read` calls. The buffer size determines the syscall cadence:
    /// one read per 64 KiB consumed, not one per record.
    pub fn seek_to(&mut self, start: u64) -> std::io::Result<()> {
        self.seek_count += 1;
        self.inner.seek(SeekFrom::Start(start))?;
        Ok(())
    }

    pub fn read(&mut self, out: &mut [u8]) -> std::io::Result<()> {
        self.read_count += 1;
        self.read_bytes += out.len() as u64;
        let n = self.inner.read(out)?;
        self.last_read_n = n as u64;
        Ok(())
    }
}

/// Walk a whole log file using one of the two counters, validating every
/// frame's CRC. Returns the number of records validated.
fn walk_with_counter(counter_kind: &str, path: &Path) -> u32 {
    let file_len = std::fs::metadata(path).unwrap().len();
    let mut records: u32 = 0;
    if counter_kind == "unbuffered" {
        let mut c = UnbufferedCounter::new(path.to_path_buf());
        let mut pos: u64 = 0;
        while pos + 8 <= file_len {
            let mut header = [0u8; 8];
            c.read_at(pos, &mut header).unwrap();
            let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
            if len > 0x4000_0000 {
                break;
            }
            let mut body = vec![0u8; len as usize];
            c.read_at(pos + 8, &mut body).unwrap();
            let got = crate::crc32::crc32(&body);
            let expected = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            if got != expected {
                break;
            }
            records += 1;
            pos += 8 + len;
        }
        eprintln!(
            "EVIDENCE unbuffered cold-open: records={records} open={} seek={} read={} bytes={} last_read_n={}",
            c.open_count, c.seek_count, c.read_count, c.read_bytes, c.last_read_n
        );
        eprintln!(
            "EVIDENCE unbuffered reads-per-record = {} (2 expected: 1 header + 1 body)",
            c.read_count as f64 / records as f64
        );
        eprintln!(
            "EVIDENCE unbuffered opens-per-record = {} (2 expected: 1 per read_at call)",
            c.open_count as f64 / records as f64
        );
    } else {
        let mut c = BufferedCounter::new(path).unwrap();
        c.seek_to(0).unwrap();
        // Read the whole file in 64 KiB chunks (one `read` syscall per
        // chunk) into an in-memory Vec<u8>, then walk the Vec<u8> for CRC
        // validation. This is the "1 read per 64 KiB" pattern: 21 reads
        // for 1.36 MB, vs 20 000 reads with the unbuffered per-record
        // pattern.
        let mut all: Vec<u8> = Vec::with_capacity(file_len as usize);
        const BUF: usize = 64 * 1024;
        let mut buf = vec![0u8; BUF];
        loop {
            c.read(&mut buf).unwrap();
            let n = c.last_read_n as usize;
            if n == 0 {
                break;
            }
            let mut i = 0;
            while i < n {
                all.push(buf[i]);
                i += 1;
            }
        }
        // Walk the in-memory buffer and validate every frame's CRC.
        let mut pos: usize = 0;
        while pos + 8 <= all.len() {
            let h = [
                all[pos],
                all[pos + 1],
                all[pos + 2],
                all[pos + 3],
                all[pos + 4],
                all[pos + 5],
                all[pos + 6],
                all[pos + 7],
            ];
            let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
            if len > 0x4000_0000 {
                break;
            }
            let need = 8 + len;
            if pos + need > all.len() {
                break;
            }
            let body = &all[pos + 8..pos + need];
            let got = crate::crc32::crc32(body);
            let expected = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
            if got != expected {
                break;
            }
            records += 1;
            pos += need;
        }
        eprintln!(
            "EVIDENCE buffered cold-open: records={records} open={} seek={} read={} bytes={} last_read_n={}",
            c.open_count, c.seek_count, c.read_count, c.read_bytes, c.last_read_n
        );
        eprintln!(
            "EVIDENCE buffered reads-per-record = {} (<< 2 expected: ~1 per 64 KiB)",
            c.read_count as f64 / records as f64
        );
    }
    records
}

#[test]
fn evidence_unbuffered_two_syscalls_per_record() {
    // Cold scan of a 10k-record log with the OLD per-record open+seek+read
    // pattern. 2 read syscalls per record (1 header + 1 body). 2 opens per
    // record (the FileWriter opened a fresh handle every read_into call).
    let path = scratch_path("evidence_unbuffered.log");
    let mut log = {
        let w = FileWriter::open_append(&path).unwrap();
        let (l, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    let n = 10_000u64;
    let mut i: u64 = 0;
    while i < n {
        log.append(&synth_payload(i)).unwrap();
        i += 1;
    }
    log.sync().unwrap();
    drop(log);
    let records = walk_with_counter("unbuffered", &path);
    assert_eq!(records, n as u32);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn evidence_buffered_one_syscall_per_64kib() {
    // Cold scan of the same 10k-record log with the NEW buffered pattern.
    // ~21 reads (10k × 136 bytes ≈ 1.36 MB / 64 KiB = ~21 syscalls)
    // instead of 20 000.
    let path = scratch_path("evidence_buffered.log");
    let mut log = {
        let w = FileWriter::open_append(&path).unwrap();
        let (l, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    let n = 10_000u64;
    let mut i: u64 = 0;
    while i < n {
        log.append(&synth_payload(i)).unwrap();
        i += 1;
    }
    log.sync().unwrap();
    drop(log);
    let records = walk_with_counter("buffered", &path);
    assert_eq!(records, n as u32);
    let _ = std::fs::remove_file(&path);
}

// ─── existing-kvlog BASELINE ─────────────────────────────────────────────────────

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
        FsyncPolicy::GroupCommit {
            max_records: 256,
            max_bytes: 1024 * 1024,
            max_delay: None,
        },
        "group_commit_no_delay_old",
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
    let mut runs: Vec<f64> = Vec::new();
    let n = 100_000u64;
    for _ in 0..3 {
        let _ = std::fs::remove_file(&path);
        let start = Instant::now();
        let mut i: u64 = 0;
        while i < n {
            let payload = synth_payload(i);
            let k = format!("k{i:010}");
            let v: String = payload.iter().map(|b| format!("{b:02x}")).collect();
            kv.set(&k, &v).unwrap();
            i += 1;
        }
        let dt = start.elapsed();
        let recs_per_sec = n as f64 / dt.as_secs_f64();
        runs.push(recs_per_sec);
    }
    print_bench_row(
        "BASELINE:kvlog (no fsync)",
        "iotadb-log",
        "append throughput 100k×128B",
        &runs,
    );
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
    print_bench_row(
        &format!("iotadb-log:{label}"),
        "100k×128B appends",
        "records/sec",
        &runs,
    );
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
        FsyncPolicy::GroupCommit {
            max_records: 256,
            max_bytes: 1024 * 1024,
            max_delay: None,
        },
        "group_commit_no_delay_old",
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
    print_bench_row(
        &format!("iotadb-log:{label}"),
        "read_from(0) over 100k×128B",
        "ms",
        &runs_ms,
    );
    let _ = std::fs::remove_file(&path);
}

// ─── Open() time vs ledger size ───────────────────────────────────────────────

#[test]
#[ignore]
fn bench_open_time_vs_ledger_size() {
    for &n in &[1_000u64, 10_000, 100_000] {
        // --- iotadb-log ---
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
        let _checkpoint = log.end_offset();
        drop(log);

        // Cold open: every frame CRC verified (equal work to kvlog replay).
        let mut sdb_cold = Vec::new();
        for _ in 0..3 {
            let w = FileWriter::open_append(&path).unwrap();
            let start = Instant::now();
            let (_log2, _rep) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            sdb_cold.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        // Hot open: trusted CRC-verified checkpoint + K=64 tail-verify
        // (different work: skips 0..checkpoint scan but DOES verify the
        // K=64-record tail window for R6).
        let mut sdb_hot = Vec::new();
        for _ in 0..3 {
            let w = FileWriter::open_append(&path).unwrap();
            let start = Instant::now();
            let (_log2, _rep) = SdbLog::open_at_hot(w, path.clone(), FsyncPolicy::Manual).unwrap();
            sdb_hot.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        print_bench_row(
            &format!("iotadb-log open() COLD n={n}"),
            "scan from offset 0 (every frame CRC, buffered)",
            "ms",
            &sdb_cold,
        );
        print_bench_row(
            &format!("iotadb-log open() HOT n={n}"),
            "tail from CRC-verified checkpoint + K=64 tail-verify",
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

fn print_bench_row(label: &str, what: &str, unit: &str, runs_ms: &[f64]) {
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
    let spread = max_v - min_v;
    println!(
        "BENCH SYNTH {label} | {what} | {unit}: mean={mean:.3} min={min_v:.3} max={max_v:.3} spread={spread:.3} runs={n} per_run={:?}",
        runs_ms
    );
}

fn count_records_parseable(buf: &[u8]) -> u32 {
    use crate::crc32;
    use crate::frame::HEADER_LEN;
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

// ─── SYNTHETIC data flow: the in-memory FaultyWriter throughput ───────────────

#[test]
fn synth_in_memory_throughput_smoke() {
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
        "BENCH SYNTH iotadb-log:in-memory (EveryRecord) | 10k×128B appends | records/sec: {recs_per_sec:.0}"
    );
    let n_seen = count_records_parseable(&w.committed);
    assert_eq!(n_seen, 10_000);
}
// ─── G14: GroupCommit with `max_delay` ──────────────────────────────────────────
//
// Speed columns (SYNTHETIC; 100k × 128 B appends, final `sync()` so every policy ends
// durable; same payloads for every row; mean/min/max of 3 runs):
//   iotadb-log:every_record               — fsync per append
//   iotadb-log:group_commit_no_delay_old  — 256 rec / 1 MiB, no time bound (pre-G14)
//   iotadb-log:group_commit_delay_50ms    — same + max_delay 50 ms (SystemClock; one
//                                           `Instant::elapsed` per append)
//   BASELINE:kvlog (no fsync)             — the old kvlog write path (not equal work:
//                                           open-per-set, hex-doubled value, no fsync)

#[test]
#[ignore]
fn bench_append_throughput_group_commit_delay() {
    bench_append_throughput(
        FsyncPolicy::GroupCommit {
            max_records: 256,
            max_bytes: 1024 * 1024,
            max_delay: Some(50),
        },
        "group_commit_delay_50ms",
    );
}

// ─── G14: the un-synced window under a trickle workload ──────────────────────────
//
// SYNTHETIC. A trickle is one 128-byte append every `gap` ms. The owner loop runs
// once per `gap` (after each append: `flush_due()` for the new policy; the old policy
// has nothing to call). The window is measured from the FaultyWriter's own committed
// bytes (a record is durable iff its bytes are in `committed`), NOT from the
// tracker: records = appended - durable, ms = clock - append time of the oldest
// non-durable record. Virtual time (ManualClock), so the numbers are exact and
// repeat identically on every run.

use crate::clock::{Clock, ManualClock};
use crate::frame::HEADER_LEN;

#[derive(Clone, Copy, Default)]
struct Window {
    max_records: u64,
    max_ms: u64,
    sum_records: u64,
    steps: u64,
}

fn trickle_window(policy: FsyncPolicy, gap: u64, n: u64, quiet_ms: u64) -> (Window, u64, u64) {
    let rec_len = (HEADER_LEN + 128) as u64;
    let clock = ManualClock::new(0);
    let (mut log, _) = SdbLog::open_with_clock(
        FaultyWriter::new(),
        PathBuf::from("(in-memory)"),
        policy,
        clock.clone(),
    )
    .unwrap();
    let mut stamped: Vec<u64> = Vec::with_capacity(n as usize);
    let mut w = Window::default();
    let observe =
        |log: &SdbLog<FaultyWriter, ManualClock>, stamped: &[u64], now: u64, w: &mut Window| {
            let durable = (log_writer_committed_len(log) / rec_len) as usize;
            let unsynced = stamped.len() - durable;
            let age = if unsynced > 0 {
                now - stamped[durable]
            } else {
                0
            };
            w.max_records = w.max_records.max(unsynced as u64);
            w.max_ms = w.max_ms.max(age);
            w.sum_records += unsynced as u64;
            w.steps += 1;
        };
    let mut i: u64 = 0;
    while i < n {
        // Sample BEFORE the owner acts this tick: that is the peak (a record has aged a
        // full `gap` since the owner last ran).
        observe(&log, &stamped, clock.now(), &mut w);
        log.append(&synth_payload(i)).unwrap();
        stamped.push(clock.now());
        log.flush_due().unwrap(); // owner loop, once per gap (no-op for the old policy)
        clock.advance(gap);
        i += 1;
    }
    // Trickle stops. The owner loop keeps ticking every `gap` for `quiet_ms`.
    let mut t = 0;
    while t < quiet_ms {
        log.flush_due().unwrap();
        clock.advance(gap);
        t += gap;
    }
    let durable = (log_writer_committed_len(&log) / rec_len) as usize;
    let unsynced = stamped.len() - durable;
    let age = if unsynced > 0 {
        clock.now() - stamped[durable]
    } else {
        0
    };
    (w, unsynced as u64, age)
}

fn log_writer_committed_len(log: &SdbLog<FaultyWriter, ManualClock>) -> u64 {
    log.writer().committed.len() as u64
}

#[test]
#[ignore]
fn bench_unsynced_window_trickle() {
    let old = FsyncPolicy::GroupCommit {
        max_records: 256,
        max_bytes: 1024 * 1024,
        max_delay: None,
    };
    let new = FsyncPolicy::GroupCommit {
        max_records: 256,
        max_bytes: 1024 * 1024,
        max_delay: Some(50),
    };
    for gap in [1u64, 10, 100] {
        let n = 5_000u64;
        for (label, p) in [("old(no delay)", old), ("new(max_delay=50ms)", new)] {
            let (w, left_records, left_ms) = trickle_window(p, gap, n, 10_000);
            println!(
                "BENCH SYNTH unsynced-window | {label} | trickle 1x128B/{gap}ms x{n}, owner loop every {gap}ms, peak sampled just before the owner acts | \
                 during trickle: max={}rec/{}ms mean={:.1}rec | 10s after the trickle stops: {}rec/{}ms still unsynced \
                 | virtual clock, deterministic (identical on every run)",
                w.max_records,
                w.max_ms,
                w.sum_records as f64 / w.steps as f64,
                left_records,
                left_ms,
            );
        }
    }
}

/// Real-clock cross-check of the same thing (SystemClock, real sleeps, 3 runs): 300
/// appends 2 ms apart, `flush_due` after each, window measured against `Instant`.
#[test]
#[ignore]
fn bench_unsynced_window_trickle_real_clock() {
    use crate::clock::SystemClock;
    let rec_len = (HEADER_LEN + 128) as u64;
    for (label, delay) in [
        ("old(no delay)", None),
        ("new(max_delay=50ms)", Some(50u64)),
    ] {
        let mut max_ms_runs: Vec<f64> = Vec::new();
        let mut max_rec_runs: Vec<f64> = Vec::new();
        for _ in 0..3 {
            let (mut log, _) = SdbLog::open_with_clock(
                FaultyWriter::new(),
                PathBuf::from("(in-memory)"),
                FsyncPolicy::GroupCommit {
                    max_records: 256,
                    max_bytes: 1024 * 1024,
                    max_delay: delay,
                },
                SystemClock::new(),
            )
            .unwrap();
            let t0 = Instant::now();
            let mut stamped: Vec<f64> = Vec::new();
            let (mut max_ms, mut max_rec) = (0f64, 0u64);
            for i in 0..300u64 {
                // Sample BEFORE the owner acts (after the 2 ms sleep): the peak.
                let durable = (log.writer().committed.len() as u64 / rec_len) as usize;
                if durable < stamped.len() {
                    max_rec = max_rec.max((stamped.len() - durable) as u64);
                    let age = t0.elapsed().as_secs_f64() * 1000.0 - stamped[durable];
                    if age > max_ms {
                        max_ms = age;
                    }
                }
                log.append(&synth_payload(i)).unwrap();
                stamped.push(t0.elapsed().as_secs_f64() * 1000.0);
                log.flush_due().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            max_ms_runs.push(max_ms);
            max_rec_runs.push(max_rec as f64);
        }
        print_bench_row(
            &format!("unsynced-window {label}"),
            "real clock, 300 appends 2ms apart, max age",
            "ms",
            &max_ms_runs,
        );
        print_bench_row(
            &format!("unsynced-window {label}"),
            "real clock, 300 appends 2ms apart, max records",
            "records",
            &max_rec_runs,
        );
    }
}

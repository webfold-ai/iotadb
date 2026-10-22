//! Zero-filled tails: recovery and the read path must agree that a length-0
//! frame is torn, not an empty record (G3b; finding from saga G11c, SYNTHETIC
//! inputs).
//!
//! A crash can leave a zero-filled tail (the filesystem extends the file before
//! the data lands). `[0;8]` is `len = 0, crc32 = 0`, and CRC32 of nothing is 0,
//! so it *looks* like a valid empty frame to a scan that only checks the CRC.
//! The read path (`Log::read_from` / `Log::tail`) has always rejected length 0
//! (`InvalidLength(0)`); recovery used to keep it, so a log recovered "clean"
//! over a zero tail was unreadable.
//!
//! Three groups:
//! 1. regression: zero tails of 8, 16 and 4096 bytes after N valid records.
//! 2. differential: sangdb-log against an inline copy of the reference
//!    `recover` over every truncation, every single-bit flip, and zero / junk
//!    tails of a small log; recovery on a real file, recovery in memory, and
//!    the read path on raw bytes with no recovery in between.
//! 3. `append` refuses an empty payload (it would write `[0;8]`, which
//!    recovery now treats as torn, silently dropping everything after it).
//!
//! The on-disk frame is unchanged: `[len u32 BE][crc32 u32 BE][payload]`.

use sangdb_log::{FaultyWriter, FileWriter, FsyncPolicy, Log, WriterError};
use std::io::Write;
use std::path::PathBuf;

// ─── reference: copy of the pure `frame::recover` rules ────────────────────
//
// Source: Tasmanian-Cloud/saga, crates/fleet-lease/src/frame.rs, `main` at
// commit ef21a9a2f8f5570649517752e2224dfac3d8dc83 (`crc32`, `read_be_u32`,
// `frame_end`, `recover`, `encode_frame`). Inlined verbatim in rule, not
// imported: it uses its own CRC, so it is independent of sangdb-log's.

const REF_HEADER_LEN: usize = 8;
const REF_MAX_LEN: u32 = 0x4000_0000;
const POLY: u32 = 0xEDB8_8320;

fn ref_crc32(bytes: &[u8]) -> u32 {
    let mut c: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 == 1 { (c >> 1) ^ POLY } else { c >> 1 };
        }
    }
    c ^ 0xFFFF_FFFF
}

fn ref_be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn ref_encode_frame(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.is_empty() || payload.len() > REF_MAX_LEN as usize {
        return None;
    }
    let mut out = Vec::with_capacity(REF_HEADER_LEN + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&ref_crc32(payload).to_be_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

fn ref_frame_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.len() < start || bytes.len() - start < REF_HEADER_LEN {
        return None;
    }
    let len = ref_be_u32(bytes, start);
    let crc = ref_be_u32(bytes, start + 4);
    if len == 0 || len > REF_MAX_LEN {
        return None;
    }
    let payload_start = start + REF_HEADER_LEN;
    if bytes.len() - payload_start < len as usize {
        return None;
    }
    let end = payload_start + len as usize;
    if ref_crc32(&bytes[payload_start..end]) == crc {
        Some(end)
    } else {
        None
    }
}

/// `(payloads of the valid frames, valid_len)`.
fn ref_recover(bytes: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let mut records = Vec::new();
    let mut pos = 0;
    while let Some(end) = ref_frame_end(bytes, pos) {
        records.push(bytes[pos + REF_HEADER_LEN..end].to_vec());
        pos = end;
    }
    (records, pos)
}

// ─── helpers ───────────────────────────────────────────────────────────────

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).unwrap();
    // Tests run on parallel threads: one file per (name, thread).
    p.push(format!("{name}.{:?}", std::thread::current().id()).replace(['(', ')'], ""));
    let _ = std::fs::remove_file(&p);
    p
}

/// A small, fixed log: four records of different sizes (SYNTHETIC payloads).
fn payloads() -> Vec<Vec<u8>> {
    vec![
        b"a".to_vec(),
        b"hello".to_vec(),
        (0u8..17).collect(),
        vec![0xAB; 40],
    ]
}

fn encode_all(ps: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in ps {
        out.extend_from_slice(&ref_encode_frame(p).unwrap());
    }
    out
}

/// What a recovery pass observed.
#[derive(Debug, PartialEq, Eq)]
struct Observed {
    records: Vec<Vec<u8>>,
    valid_bytes: u64,
    bytes_dropped: u64,
    /// Bytes left in the backing store after `open` returned.
    len_after: u64,
}

/// What the reference says recovery must observe over `bytes`.
fn expected(bytes: &[u8]) -> Observed {
    let (records, valid) = ref_recover(bytes);
    Observed {
        records,
        valid_bytes: valid as u64,
        bytes_dropped: (bytes.len() - valid) as u64,
        len_after: valid as u64,
    }
}

/// Collect `Ok` payloads from an iterator of read results; every `Err` is
/// returned as the second value (after recovery there must be none).
fn drain<I, E: std::fmt::Debug>(it: I) -> (Vec<Vec<u8>>, Vec<String>)
where
    I: Iterator<Item = Result<sangdb_log::IterRecord, E>>,
{
    let mut ok = Vec::new();
    let mut errs = Vec::new();
    for r in it {
        match r {
            Ok(rec) => ok.push(rec.payload),
            Err(e) => {
                errs.push(format!("{e:?}"));
                break; // the iterator does not advance past an error
            }
        }
    }
    (ok, errs)
}

/// Recovery on a real file: write `bytes`, `Log::open`, read back through the
/// read path (which must be error-free once recovery returned).
fn observe_file(name: &str, bytes: &[u8]) -> Observed {
    let path = scratch(name);
    std::fs::write(&path, bytes).unwrap();
    let w = FileWriter::open_append(&path).unwrap();
    let (log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual)
        .unwrap_or_else(|e| panic!("open failed on {} bytes: {e}", bytes.len()));
    let (records, errs) = drain(log.read_from(0));
    assert!(
        errs.is_empty(),
        "read path errored after recovery: {errs:?} (input {} bytes)",
        bytes.len()
    );
    drop(log);
    let len_after = std::fs::metadata(&path).unwrap().len();
    let _ = std::fs::remove_file(&path);
    Observed {
        records,
        valid_bytes: rep.valid_bytes,
        bytes_dropped: rep.bytes_dropped,
        len_after,
    }
}

/// Recovery in memory (the `replay_via_read_into` path, `"(in-memory)"`).
fn observe_mem(bytes: &[u8]) -> Observed {
    let mut w = FaultyWriter::new();
    w.seed_committed(bytes);
    let (log, rep) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::Manual)
        .unwrap_or_else(|e| panic!("mem open failed on {} bytes: {e}", bytes.len()));
    let (records, errs) = drain(log.read_from(0));
    assert!(
        errs.is_empty(),
        "read path errored after in-memory recovery: {errs:?}"
    );
    let len_after = log.current_len();
    Observed {
        records,
        valid_bytes: rep.valid_bytes,
        bytes_dropped: rep.bytes_dropped,
        len_after,
    }
}

/// The read path on raw bytes with NO recovery in between: open a log on an
/// empty file, then append `bytes` behind its back (the cross-process
/// scenario `Log::tail` exists for) and walk `tail(0)`. Returns the `Ok`
/// payloads before the first non-`Ok` step, and that step (`None` = clean EOF).
fn read_path_raw(name: &str, bytes: &[u8]) -> (Vec<Vec<u8>>, Option<String>) {
    let path = scratch(name);
    let w = FileWriter::open_append(&path).unwrap();
    let (log, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
    }
    let (records, errs) = drain(log.tail(0));
    drop(log);
    let _ = std::fs::remove_file(&path);
    (records, errs.into_iter().next())
}

// ─── 1. regression ─────────────────────────────────────────────────────────

fn regression_for_tail(zeros: usize) {
    const N: usize = 3;
    let ps: Vec<Vec<u8>> = payloads().into_iter().take(N).collect();
    let valid = encode_all(&ps);
    let mut bytes = valid.clone();
    bytes.extend(std::iter::repeat(0u8).take(zeros));

    let name = format!("zt_regress_{zeros}.log");
    let path = scratch(&name);
    std::fs::write(&path, &bytes).unwrap();

    // open must succeed, keep exactly N records, and truncate the zeros.
    let w = FileWriter::open_append(&path).unwrap();
    let (mut log, rep) =
        Log::open(w, path.clone(), FsyncPolicy::Manual).expect("open on a zero tail");
    assert_eq!(rep.valid_bytes, valid.len() as u64, "zeros={zeros}");
    assert_eq!(rep.bytes_dropped, zeros as u64, "zeros={zeros}");
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        valid.len() as u64,
        "tail not truncated"
    );
    let (got, errs) = drain(log.read_from(0));
    assert!(
        errs.is_empty(),
        "read path errored after recovery: {errs:?}"
    );
    assert_eq!(got, ps, "zeros={zeros}: exactly N records");

    // append after recovery lands at the truncation point; reopen keeps N+1.
    let off = log.append(b"after-recovery").unwrap();
    assert_eq!(off, valid.len() as u64);
    log.sync().unwrap();
    drop(log);
    let w = FileWriter::open_append(&path).unwrap();
    let (log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(rep.bytes_dropped, 0, "clean reopen");
    let (got, errs) = drain(log.read_from(0));
    assert!(errs.is_empty(), "{errs:?}");
    let mut want = ps.clone();
    want.push(b"after-recovery".to_vec());
    assert_eq!(
        got, want,
        "zeros={zeros}: N+1 records after append + reopen"
    );
    drop(log);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn zero_tail_8_is_truncated_and_log_stays_usable() {
    regression_for_tail(8);
}

#[test]
fn zero_tail_16_is_truncated_and_log_stays_usable() {
    regression_for_tail(16);
}

#[test]
fn zero_tail_4096_is_truncated_and_log_stays_usable() {
    regression_for_tail(4096);
}

#[test]
fn zero_tail_is_truncated_in_memory_too() {
    let ps = payloads();
    let valid = encode_all(&ps);
    for zeros in [8usize, 16, 4096] {
        let mut bytes = valid.clone();
        bytes.extend(std::iter::repeat(0u8).take(zeros));
        assert_eq!(observe_mem(&bytes), expected(&bytes), "zeros={zeros}");
    }
}

#[test]
fn only_zeros_is_an_empty_log() {
    for zeros in [1usize, 7, 8, 9, 16, 4096] {
        let bytes = vec![0u8; zeros];
        assert_eq!(
            observe_file("zt_only_zeros.log", &bytes),
            expected(&bytes),
            "zeros={zeros}"
        );
        assert_eq!(observe_mem(&bytes), expected(&bytes), "mem zeros={zeros}");
    }
}

// ─── 2. differential against the reference ─────────────────────────────────

/// One input through all three sangdb-log paths against the reference.
fn check(tag: &str, bytes: &[u8]) {
    let want = expected(bytes);
    assert_eq!(
        observe_file("zt_diff.log", bytes),
        want,
        "file recovery, {tag}"
    );
    assert_eq!(observe_mem(bytes), want, "in-memory recovery, {tag}");
    // The read path on the raw bytes yields exactly the reference's records
    // and then stops (an error or clean EOF, never a further record).
    let (records, _stop) = read_path_raw("zt_diff_raw.log", bytes);
    assert_eq!(records, want.records, "read path on raw bytes, {tag}");
}

/// Deterministic xorshift (SYNTHETIC junk, no external RNG).
fn junk(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed | 1;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 24) as u8
        })
        .collect()
}

#[test]
fn differential_every_truncation() {
    let log = encode_all(&payloads());
    for cut in 0..=log.len() {
        check(&format!("truncate at {cut}/{}", log.len()), &log[..cut]);
    }
}

#[test]
fn differential_every_single_bit_flip() {
    let log = encode_all(&payloads());
    for byte in 0..log.len() {
        for bit in 0..8 {
            let mut b = log.clone();
            b[byte] ^= 1 << bit;
            check(&format!("flip byte {byte} bit {bit}"), &b);
        }
    }
}

#[test]
fn differential_zero_and_junk_tails_at_every_frame_boundary() {
    let ps = payloads();
    let mut boundaries = vec![0usize];
    for k in 1..=ps.len() {
        boundaries.push(encode_all(&ps[..k]).len());
    }
    let full = encode_all(&ps);
    for &at in &boundaries {
        for zeros in [1usize, 4, 7, 8, 9, 15, 16, 17, 64, 4096] {
            let mut b = full[..at].to_vec();
            b.extend(std::iter::repeat(0u8).take(zeros));
            check(&format!("{zeros} zeros after boundary {at}"), &b);
        }
        for seed in 1..=8u64 {
            for n in [1usize, 8, 9, 33] {
                let mut b = full[..at].to_vec();
                b.extend(junk(seed * 0x9E37_79B9 + at as u64, n));
                check(&format!("junk seed {seed} len {n} after boundary {at}"), &b);
            }
        }
    }
}

#[test]
fn differential_zero_fill_replacing_the_rest_of_the_log() {
    // The extend-before-data-lands crash: the file has the right size but the
    // bytes from some point on are zero.
    let log = encode_all(&payloads());
    for from in 0..=log.len() {
        let mut b = log.clone();
        for x in &mut b[from..] {
            *x = 0;
        }
        check(&format!("zero-filled from {from}"), &b);
    }
}

#[test]
fn reference_agrees_the_zero_frame_is_not_a_record() {
    // Sanity on the reference itself: [0;8] is a CRC-valid-looking empty frame
    // (crc32("") == 0) that the reference refuses.
    assert_eq!(ref_crc32(b""), 0);
    assert_eq!(ref_frame_end(&[0u8; 8], 0), None);
    assert_eq!(ref_recover(&[0u8; 4096]), (Vec::<Vec<u8>>::new(), 0));
}

#[test]
fn read_path_rejects_a_zero_frame_without_recovery() {
    // Kills "make length 0 valid in the read path": nothing recovers between
    // the append and the read, so only `read_step` can reject it.
    let ps = payloads();
    let mut bytes = encode_all(&ps);
    bytes.extend_from_slice(&[0u8; 8]);
    let (records, stop) = read_path_raw("zt_read_raw.log", &bytes);
    assert_eq!(records, ps);
    assert_eq!(stop.as_deref(), Some("InvalidLength(0)"));
}

// ─── 3. append refuses an empty payload ────────────────────────────────────

#[test]
fn append_of_an_empty_payload_is_refused_and_writes_nothing() {
    let path = scratch("zt_append_empty.log");
    let w = FileWriter::open_append(&path).unwrap();
    let (mut log, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    log.append(b"one").unwrap();
    let before = log.end_offset();
    match log.append(b"") {
        Err(WriterError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput),
        other => panic!("empty append must be refused with InvalidInput, got {other:?}"),
    }
    assert_eq!(
        log.end_offset(),
        before,
        "a refused append must not advance the log"
    );
    log.append(b"two").unwrap();
    log.sync().unwrap();
    drop(log);
    let w = FileWriter::open_append(&path).unwrap();
    let (log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(rep.bytes_dropped, 0);
    let (got, errs) = drain(log.read_from(0));
    assert!(errs.is_empty());
    assert_eq!(got, vec![b"one".to_vec(), b"two".to_vec()]);
    drop(log);
    let _ = std::fs::remove_file(&path);
}

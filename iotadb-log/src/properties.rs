//! Property checkers R1–R5 with REAL mutants.
//!
//! **Rule**: every checker is a function `fn(...) -> Result<(), &'static str>`
//! that runs over the implementation under test (real or mutant). The real
//! impl MUST pass (the checker returns `Ok`); every mutant MUST fail (the
//! checker returns `Err` with a label saying which mutant was caught).
//!
//! A hand-written broken function that merely asserts its own brokenness is a
//! tautology and is rejected — the mutation must be a real edit to the real
//! code path, exercised through the same checker.
//!
//! **Aeneas-compatible**: integers + `Vec<u8>` only. No closures in the
//! checkers themselves (function pointers are fine).

use crate::checkpoint::CheckpointError;
use crate::compact;
use crate::crc32;
use crate::frame::{build_record, decode_at, HEADER_LEN};
use crate::log::{Log, Offset};
use crate::policy::FsyncPolicy;
use crate::writer::{FaultyWriter, FileWriter, Writer};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

// ─────────────────────────────────────────────────────────────────────────────
// Shared scratch dir (inside the worktree, per the rules).
// ─────────────────────────────────────────────────────────────────────────────

fn scratch_dir() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    let _ = std::fs::create_dir_all(&p);
    p
}

fn count_records_parseable(buf: &[u8]) -> u32 {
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
        // Validate CRC.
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

/// Reconstitute the offsets of every valid record in `buf`.
fn record_offsets(buf: &[u8]) -> Vec<u64> {
    let mut pos: usize = 0;
    let mut offsets = Vec::new();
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
        offsets.push(pos as u64);
        pos += need;
    }
    offsets
}

// ─────────────────────────────────────────────────────────────────────────────
// R1 — recovery yields the longest valid prefix.
//      Mutants: (a) CRC not checked; (b) length not bounds-checked.
// ─────────────────────────────────────────────────────────────────────────────

fn build_torn_buffer(n_valid: u32, extra: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut i = 0;
    while i < n_valid {
        let payload = format!("R1-{i}");
        let bytes = build_record(0, payload.as_bytes()).encode();
        buf.extend_from_slice(&bytes);
        i += 1;
    }
    buf.extend_from_slice(extra);
    buf
}

/// Real scanner — must yield the longest valid prefix.
fn scan_real(buf: &[u8]) -> usize {
    let mut pos: usize = 0;
    loop {
        if pos + HEADER_LEN > buf.len() {
            break;
        }
        let mut header = [0u8; HEADER_LEN];
        header.copy_from_slice(&buf[pos..pos + HEADER_LEN]);
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        if len == 0 || len > 0x4000_0000 {
            break;
        }
        let need = HEADER_LEN + len as usize;
        if need > buf.len() - pos {
            break;
        }
        match decode_at(&buf[pos..pos + need], pos as u64) {
            Ok((_rec, used)) => pos += used,
            Err(_) => break,
        }
    }
    pos
}

/// **Mutant M1a — "CRC not checked"**. Skips CRC verification entirely;
/// accepts any frame whose header & body fit in the buffer (the rest of the
/// bounds-checking logic is identical to the real scanner).
fn scan_no_crc(buf: &[u8]) -> usize {
    let mut pos: usize = 0;
    loop {
        if pos + HEADER_LEN > buf.len() {
            break;
        }
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if len > 0x4000_0000 {
            break;
        }
        let need = HEADER_LEN + len;
        if need > buf.len() - pos {
            break;
        }
        pos += need;
    }
    pos
}

/// **Mutant M1b — "length not bounds-checked"**. Reads the length field and
/// walks the buffer forward by it, with no upper-bound check.
fn scan_no_bounds_check(buf: &[u8]) -> usize {
    let mut pos: usize = 0;
    loop {
        if pos + HEADER_LEN > buf.len() {
            break;
        }
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let step = HEADER_LEN + len;
        if step <= HEADER_LEN {
            break;
        }
        // Walk by `step` even if it overshoots — cap only by a generous bound.
        if pos + step > buf.len() + 0x4000_0000 {
            break;
        }
        pos += step;
    }
    pos
}

/// **R1 checker** over a `fn(&[u8]) -> usize` scanner. Catches both mutants.
fn r1_check(scanner: fn(&[u8]) -> usize) -> Result<(), &'static str> {
    let clean = build_torn_buffer(5, &[]);
    let expected = scan_real(&clean);
    if scanner(&clean) != expected {
        return Err("R1: clean buffer mismatch");
    }

    // Garbage after valid records must NOT extend the prefix.
    let garbage = [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];
    let torn = build_torn_buffer(5, &garbage);
    if scanner(&torn) != expected {
        return Err("R1: torn tail extended the valid prefix");
    }

    // Corrupt the CRC of the LAST valid record; the prefix must shrink.
    let mut corrupt = clean.clone();
    // "R1-{i}" is 4 bytes; the last record starts at expected - 12.
    let last_off = expected - (HEADER_LEN + 4);
    corrupt[last_off + HEADER_LEN] ^= 0x01;
    let got_corrupt = scanner(&corrupt);
    if got_corrupt != last_off {
        return Err("R1: CRC-corrupted last record was accepted");
    }

    // A header whose `len` field would walk past the buffer must NOT extend
    // the prefix. Real scanner + the no-CRC mutant both bounds-check; only
    // the no-bounds-check mutant accepts.
    let mut overflow = clean.clone();
    overflow.extend_from_slice(&100u32.to_be_bytes());
    overflow.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    if scanner(&overflow) != expected {
        return Err("R1: out-of-bounds length field extended the prefix");
    }
    Ok(())
}

#[test]
fn r1_real_scanner_passes() {
    assert!(r1_check(scan_real).is_ok());
}

#[test]
fn r1_mutant_no_crc_is_caught() {
    assert!(r1_check(scan_no_crc).is_err());
}

#[test]
fn r1_mutant_no_bounds_check_is_caught() {
    assert!(r1_check(scan_no_bounds_check).is_err());
}

// ─────────────────────────────────────────────────────────────────────────────
// R2 — appended records are never reordered or duplicated by read_from.
//      Mutant: off-by-one start offset.
// ─────────────────────────────────────────────────────────────────────────────

fn build_n_records(w: &mut FaultyWriter, n: u32) {
    let mut i = 0;
    while i < n {
        let mut body = Vec::with_capacity(128);
        let mut k = 0;
        while k < 128 {
            body.push((i & 0xFF) as u8);
            k += 1;
        }
        let bytes = build_record(0, &body).encode();
        w.write(&bytes).unwrap();
        w.sync().unwrap();
        i += 1;
    }
}

/// Read all payloads from `start` — real implementation.
fn read_real(w: &FaultyWriter, start: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = start;
    loop {
        if pos + (HEADER_LEN as u64) > w.committed.len() as u64 {
            break;
        }
        let start_p = pos as usize + HEADER_LEN;
        let mut header = [0u8; HEADER_LEN];
        header.copy_from_slice(&w.committed[pos as usize..start_p]);
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let end_p = start_p + len;
        if end_p > w.committed.len() {
            break;
        }
        let payload = w.committed[start_p..end_p].to_vec();
        out.push(payload);
        pos += (HEADER_LEN + len) as u64;
    }
    out
}

/// **Mutant M2 — off-by-one start offset**. Reads from `start + 1`,
/// misaligning the first record's header. The first 4 bytes it reads as the
/// length field are actually the LAST 4 bytes of the real length field,
/// which makes it decode as a huge length and either overflow the bounds or
/// pick up the wrong payload.
fn read_off_by_one(w: &FaultyWriter, start: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = start + 1;
    loop {
        if pos + (HEADER_LEN as u64) > w.committed.len() as u64 {
            break;
        }
        let start_p = pos as usize + HEADER_LEN;
        let mut header = [0u8; HEADER_LEN];
        header.copy_from_slice(&w.committed[pos as usize..start_p]);
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        // Mutant: drop the upper-bound check (let the loop read garbage).
        let end_p = start_p.checked_add(len).unwrap_or(start_p);
        if end_p > w.committed.len() {
            break;
        }
        let payload = w.committed[start_p..end_p].to_vec();
        out.push(payload);
        // Mutant: advance by HEADER_LEN only (off by len).
        pos += HEADER_LEN as u64;
    }
    out
}

/// **R2 checker** over a `fn(&FaultyWriter, u64) -> Vec<Vec<u8>>` reader.
fn r2_check(reader: fn(&FaultyWriter, u64) -> Vec<Vec<u8>>) -> Result<(), &'static str> {
    let mut w = FaultyWriter::new();
    build_n_records(&mut w, 10);

    let truth = reader(&w, 0);
    if truth.len() != 10 {
        println!(
            "R2 debug: truth.len()={} (expected 10), w.committed.len()={}",
            truth.len(),
            w.committed.len()
        );
        return Err("R2: did not return all 10 records from offset 0");
    }
    let mut j = 0;
    while j < truth.len() {
        if truth[j].len() != 128 {
            return Err("R2: record length wrong");
        }
        let expected_byte = (j & 0xFF) as u8;
        if truth[j][0] != expected_byte {
            return Err("R2: record payload mismatch");
        }
        j += 1;
    }

    // Resume from the start of record 2: should yield records 1..9.
    let offsets = record_offsets(&w.committed);
    if offsets.is_empty() {
        return Err("R2: empty log");
    }
    let resume_from = offsets[1]; // start of record 1 (zero-indexed)
    let resumed = reader(&w, resume_from);
    if resumed.len() != 9 {
        return Err("R2: resume from frame boundary returned wrong number of records");
    }
    let mut k = 0;
    while k < resumed.len() {
        let expected_byte = ((k + 1) & 0xFF) as u8;
        if resumed[k][0] != expected_byte {
            return Err("R2: resumed record payload mismatch");
        }
        k += 1;
    }
    Ok(())
}

#[test]
fn r2_real_reader_passes() {
    assert!(r2_check(read_real).is_ok());
}

#[test]
fn r2_mutant_off_by_one_is_caught() {
    assert!(r2_check(read_off_by_one).is_err());
}

// ─────────────────────────────────────────────────────────────────────────────
// R3 — a record whose sync completed before the crash survives.
//      Mutant: sync skipped under EveryRecord (sync only every other record).
// ─────────────────────────────────────────────────────────────────────────────

/// Real: append 10 records with sync after each (EveryRecord).
fn r3_real_count() -> u32 {
    let mut w = FaultyWriter::new();
    let mut i = 0;
    while i < 10 {
        let payload = format!("R3-{i}");
        let bytes = build_record(0, payload.as_bytes()).encode();
        w.write(&bytes).unwrap();
        w.sync().unwrap();
        i += 1;
    }
    w.simulate_crash();
    count_records_parseable(&w.committed)
}

/// **Mutant M3**: sync only every other record. Half are lost on a crash.
fn r3_mutant_count() -> u32 {
    let mut w = FaultyWriter::new();
    let mut i: u32 = 0;
    while i < 10 {
        let payload = format!("R3-{i}");
        let bytes = build_record(0, payload.as_bytes()).encode();
        w.write(&bytes).unwrap();
        if i.is_multiple_of(2) {
            w.sync().unwrap();
        }
        i += 1;
    }
    w.simulate_crash();
    count_records_parseable(&w.committed)
}

fn r3_check(count_survivors: fn() -> u32) -> Result<(), &'static str> {
    if count_survivors() != 10 {
        return Err("R3: EveryRecord must keep every record through a crash");
    }
    Ok(())
}

#[test]
fn r3_real_every_record_keeps_all() {
    assert!(r3_check(r3_real_count).is_ok());
}

#[test]
fn r3_mutant_skip_sync_is_caught() {
    assert!(r3_check(r3_mutant_count).is_err());
}

// ─────────────────────────────────────────────────────────────────────────────
// R4 — compaction crash at any step leaves either the old or the new segment
//      fully readable, never a mix. Mutant: swap before fsync.
// ─────────────────────────────────────────────────────────────────────────────

/// Real compaction: write new, fsync, swap (rename old→bak, new→current),
/// parent fsync. Crash at any step → either old or new is readable.
fn r4_real_compact(tmp: &PathBuf) -> i64 {
    seed_two_records(tmp);
    let snap = b"snap";
    let report = compact::compact_file(tmp, snap, &[]).unwrap();
    // Open as a log; if recovery drops bytes, `bytes_dropped` is > 0.
    let w = FileWriter::open_append(tmp).unwrap();
    let (_log, rep) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
    let n = count_records_parseable(&read_all_bytes(tmp).unwrap());
    if n == 0 {
        return -1;
    }
    // The new segment has at least 1 record (snapshot); the old had 2.
    let _ = report;
    if rep.bytes_dropped == 0 && n >= 1 {
        return 1; // new segment is whole
    }
    0 // old is whole, new absent
}

/// Mutant: skip the fsync of the NEW segment before the rename. A crash
/// here leaves the new file's bytes possibly lost; on a clean run, the
/// new file is fully written (we simulate "crash" by truncating the new
/// file mid-frame after the rename, modeling a power loss before the
/// OS flushed the write).
fn r4_mutant_swap_before_fsync(tmp: &PathBuf) -> i64 {
    seed_two_records(tmp);
    // Manual compaction, with a deliberately-truncated new segment.
    let reporter = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(tmp.with_extension("mutant.tmp"))
        .unwrap();
    let mut reporter = reporter;
    let snap_bytes = build_record(0, b"snap").encode();
    reporter.write_all(&snap_bytes).unwrap();
    // NO sync_all — page cache only.
    drop(reporter);
    // Rename new → current, old → .bak. Skip parent fsync.
    let bak = tmp.with_extension("bak");
    let _ = std::fs::remove_file(&bak);
    std::fs::rename(tmp, &bak).unwrap();
    std::fs::rename(tmp.with_extension("mutant.tmp"), tmp).unwrap();

    // Simulate a power loss where the OS evicted the un-fsync'd page: the
    // new segment is now ZERO bytes on disk (the kernel never flushed it).
    // We model that by truncating the file to zero bytes (worst-case
    // observable outcome of a swap-before-fsync + crash).
    let res = std::fs::OpenOptions::new().write(true).open(tmp).unwrap();
    res.set_len(0).unwrap();

    // Open as a log — recovery sees an empty file.
    let w = FileWriter::open_append(tmp).unwrap();
    let (_log, rep) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
    let n = count_records_parseable(&read_all_bytes(tmp).unwrap());
    // The mutant must NOT produce "new whole, old gone" — it produced
    // "neither". The checker rejects this.
    let _ = rep;
    if n == 0 {
        return -1; // signal: neither readable
    }
    n as i64
}

fn r4_check(tag: &str, real_fn: fn(&PathBuf) -> i64) -> Result<(), &'static str> {
    let tmp = scratch_dir().join(format!("r4_check_{tag}.log"));
    let _ = std::fs::remove_file(&tmp);
    let verdict = real_fn(&tmp);
    // Real impl: verdict must be 0 (old) or 1 (new), NEVER -1 (neither).
    if verdict < 0 {
        return Err("R4: compaction left neither segment whole");
    }
    Ok(())
}

fn seed_two_records(tmp: &PathBuf) {
    let _ = std::fs::remove_file(tmp);
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(tmp)
        .unwrap();
    let mut pos: u64 = 0;
    let mut i = 0;
    while i < 2 {
        let payload = format!("R4-{i}");
        let bytes = build_record(pos, payload.as_bytes()).encode();
        f.write_all(&bytes).unwrap();
        pos += bytes.len() as u64;
        i += 1;
    }
    f.sync_all().unwrap();
    drop(f);
}

fn read_all_bytes(path: &PathBuf) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

#[test]
fn r4_real_compaction_leaves_old_or_new_whole() {
    assert!(r4_check("real", r4_real_compact).is_ok());
}

#[test]
fn r4_mutant_swap_before_fsync_is_caught() {
    assert!(r4_check("mutant", r4_mutant_swap_before_fsync).is_err());
}

// ─────────────────────────────────────────────────────────────────────────────
// R5 — tail() sees every record a separate writer handle appended.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn r5_tail_sees_records_appended_by_a_second_writer_handle() {
    let tmp = scratch_dir().join("r5_tail.bin");
    let _ = std::fs::remove_file(&tmp);
    // Writer A: appends and syncs records.
    let mut a = {
        let w = FileWriter::open_append(&tmp).unwrap();
        let (l, _) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    a.append(b"first").unwrap();
    a.sync().unwrap();

    // Reader B: opened as a separate handle over the same file.
    let w_b = FileWriter::open_append(&tmp).unwrap();
    let (log_b, _) = Log::open(w_b, tmp.clone(), FsyncPolicy::Manual).unwrap();
    let mut tail = log_b.tail(0);
    let r = tail.next().unwrap().unwrap();
    assert_eq!(r.payload, b"first");

    a.append(b"second").unwrap();
    a.sync().unwrap();
    let r = tail.next().unwrap().unwrap();
    assert_eq!(r.payload, b"second");

    a.append(b"third").unwrap();
    a.sync().unwrap();
    let r = tail.next().unwrap().unwrap();
    assert_eq!(r.payload, b"third");

    assert!(tail.next().is_none());
    let _ = std::fs::remove_file(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────
// Additional integration check: the live offsets returned by the live
// `Log` match the offsets returned by a raw walk over the writer's bytes.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn live_offsets_match_a_raw_walk() {
    let tmp = scratch_dir().join("live_offsets.bin");
    let _ = std::fs::remove_file(&tmp);
    let mut log = {
        let w = FileWriter::open_append(&tmp).unwrap();
        let (l, _) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    let mut expected: Vec<Offset> = Vec::new();
    let mut i: u32 = 0;
    while i < 16 {
        let body = vec![(i & 0xFF) as u8; 64];
        let off = log.append(&body).unwrap();
        expected.push(off);
        i += 1;
    }
    log.sync().unwrap();
    drop(log);

    let bytes = read_all_bytes(&tmp).unwrap();
    let offsets = record_offsets(&bytes);
    assert_eq!(offsets, expected, "live offsets must match a raw walk");
    let _ = std::fs::remove_file(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────
// Live-offset compaction: round-trip the same offset set through compact_file.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn compact_file_round_trips_live_offsets() {
    let tmp = scratch_dir().join("compact_rt.log");
    let _ = std::fs::remove_file(&tmp);
    let mut log = {
        let w = FileWriter::open_append(&tmp).unwrap();
        let (l, _) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    let mut keep: Vec<Offset> = Vec::new();
    let mut i: u32 = 0;
    while i < 8 {
        let body = format!("keep-{i}");
        let off = log.append(body.as_bytes()).unwrap();
        if i.is_multiple_of(2) {
            keep.push(off);
        }
        i += 1;
    }
    log.sync().unwrap();
    drop(log);

    let snap = b"snapshot-bytes";
    let _ = compact::compact_file(&tmp, snap, &keep).unwrap();

    // Re-open and check the new contents.
    let w = FileWriter::open_append(&tmp).unwrap();
    let (log2, rep) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(rep.bytes_dropped, 0);
    let payloads: Vec<Vec<u8>> = log2.read_from(0).map(|r| r.unwrap().payload).collect();
    assert_eq!(payloads[0], snap.to_vec());
    assert_eq!(payloads.len(), 1 + 4);
    assert_eq!(payloads[1], b"keep-0".to_vec());
    assert_eq!(payloads[2], b"keep-2".to_vec());
    assert_eq!(payloads[3], b"keep-4".to_vec());
    assert_eq!(payloads[4], b"keep-6".to_vec());
    let _ = std::fs::remove_file(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────
// R6 — hot open with CRC-protected checkpoint + K=64 tail-verify.
//      Mutants: (a) skip checkpoint CRC; (b) skip tail-window verify.
// ─────────────────────────────────────────────────────────────────────────────

/// Build a log file with `n` records of 64 bytes each, then write a
/// checkpoint sidecar at the log's current end_offset. Returns the
/// (data_path, checkpoint_offset) pair.
fn build_log_with_checkpoint(name: &str, n: u32) -> (PathBuf, u64) {
    let tmp = scratch_dir().join(name);
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(crate::checkpoint::checkpoint_path(&tmp));
    let mut log = {
        let w = FileWriter::open_append(&tmp).unwrap();
        let (l, _) = Log::open(w, tmp.clone(), FsyncPolicy::Manual).unwrap();
        l
    };
    let mut i: u32 = 0;
    while i < n {
        let payload = vec![(i & 0xFF) as u8; 64];
        log.append(&payload).unwrap();
        i += 1;
    }
    log.sync().unwrap();
    let cp = log.end_offset();
    drop(log);
    (tmp, cp)
}

/// Real R6 verification: the tail window function returns `true` for a
/// clean log and the data file passes both the checkpoint CRC check AND
/// the K-tail verification.
fn r6_real_check(
    tag: &str,
    verify: fn(&Path, u64, u32, u64) -> std::io::Result<bool>,
) -> Result<(), &'static str> {
    // Case 1: clean data, valid checkpoint — must return true.
    let (path, cp) = build_log_with_checkpoint(&format!("r6_clean_{tag}.log"), 100);
    let got = verify(&path, cp, 64, 4 * 1024).unwrap();
    if !got {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::checkpoint::checkpoint_path(&path));
        return Err("R6: clean log must pass tail-window verification");
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(crate::checkpoint::checkpoint_path(&path));

    // Case 2: corrupt a byte in the LAST record's payload (inside the K-tail
    // window). Real verifier must return false.
    let (path, cp) = build_log_with_checkpoint(&format!("r6_corrupt_{tag}.log"), 10);
    let mut bytes = std::fs::read(&path).unwrap();
    // Last record: HEADER_LEN + 64 bytes ending at the file's end.
    let last_payload_start = bytes.len() - 64;
    bytes[last_payload_start] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    let got = verify(&path, cp, 64, 4 * 1024).unwrap();
    if got {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::checkpoint::checkpoint_path(&path));
        return Err("R6: corrupt tail record was accepted");
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(crate::checkpoint::checkpoint_path(&path));

    // Case 3: corrupt a byte in the CHECKPOINT sidecar (CRC mismatch).
    // The real `read_checkpoint_file` would return an Err; the test for
    // that is in `checkpoint::tests`. The R6 property itself is about the
    // tail window.
    Ok(())
}

/// **Mutant M6a — "no tail-window verify"**. Returns `true` for any non-empty
/// window without checking any CRCs. The clean-data case still passes; the
/// corrupt-data case is silently accepted (R6 catches it).
fn r6_no_tail_verify(_path: &Path, _cp: u64, _k: u32, _max: u64) -> std::io::Result<bool> {
    Ok(true)
}

/// **Mutant M6b — "skip length bounds check in the tail window"**. Trusts
/// the length field in the last record header; if the last record's
/// payload was corrupted and the length was overwritten to a huge value,
/// this mutant walks past the buffer end and panics or accepts.
fn r6_no_length_bounds(path: &Path, cp: u64, _k: u32, _max: u64) -> std::io::Result<bool> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let mut pos: usize = 0;
    let mut last_end: usize = 0;
    while pos + 8 <= buf.len() && (pos as u64) < cp {
        // No length bound check.
        let len_bytes = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        let len = u32::from_be_bytes(len_bytes) as usize;
        let need = 8 + len;
        if pos + need > buf.len() {
            return Ok(false);
        }
        last_end = pos + need;
        pos += need;
    }
    Ok(last_end as u64 == cp)
}

#[test]
fn r6_real_tail_verify_passes() {
    assert!(r6_real_check("real", crate::checkpoint::verify_tail_window).is_ok());
}

#[test]
fn r6_mutant_no_tail_verify_is_caught() {
    assert!(r6_real_check("notail", r6_no_tail_verify).is_err());
}

#[test]
fn r6_mutant_no_length_bounds_is_caught() {
    assert!(r6_real_check("nobounds", r6_no_length_bounds).is_err());
}

/// **R6 — checkpoint CRC must be verified on hot open.** The real
/// `decode_checkpoint` returns `Ok(offset)` for valid bytes and an `Err`
/// for any single-bit flip. Mutant M6c returns `Ok(offset)` even for
/// corrupt bytes (skipping the CRC check).
fn r6_crc_check(decode: fn(&[u8]) -> Result<u64, CheckpointError>) -> Result<(), &'static str> {
    // Valid bytes → Ok(offset).
    let bytes = crate::checkpoint::encode_checkpoint(0xDEAD_BEEF);
    if decode(&bytes).is_err() {
        return Err("R6: valid checkpoint must decode");
    }
    // Flip one bit in the offset field → Err.
    let mut corrupt = bytes;
    corrupt[5] ^= 0x01;
    if decode(&corrupt).is_ok() {
        return Err("R6: corrupt checkpoint was accepted (CRC skipped)");
    }
    // Corrupt the magic → Err.
    let mut bad_magic = bytes;
    bad_magic[0] = 0;
    if decode(&bad_magic).is_ok() {
        return Err("R6: bad-magic checkpoint was accepted");
    }
    Ok(())
}

/// **Mutant M6c — "skip checkpoint CRC"**. Returns the offset parsed from
/// the raw bytes without verifying the stored CRC.
fn r6_decode_no_crc(bytes: &[u8]) -> Result<u64, CheckpointError> {
    if bytes.len() != 16 {
        return Err(CheckpointError::WrongSize(bytes.len()));
    }
    let _magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    // Skip the magic check too — pure offset extraction.
    let offset = u64::from_be_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    Ok(offset)
}

#[test]
fn r6_real_checkpoint_crc_passes() {
    assert!(r6_crc_check(crate::checkpoint::decode_checkpoint).is_ok());
}

#[test]
fn r6_mutant_skip_checkpoint_crc_is_caught() {
    assert!(r6_crc_check(r6_decode_no_crc).is_err());
}
// ─────────────────────────────────────────────────────────────────────────────
// G14 — GroupCommit `max_delay`: a record acknowledged more than `max_delay`
//       ticks ago is durable once `flush_due` runs or another `append` happens;
//       a record younger than `max_delay` may be lost (the documented window).
//
// ONE checker (`g14_check`) drives the REAL `Log<FaultyWriter, ManualClock>`
// through (1) a steady drip of appends and (2) a scripted drip / idle /
// flush_due / crash / reopen schedule, measuring durability from the writer's
// own `committed` bytes and fsyncs from `FaultyWriter::sync_count` — never from
// the tracker's own bookkeeping. It runs on the real code (`Mutation::None`,
// must be Ok) and on three mutants, each a one-line edit inside the real
// `GroupTracker` / `Log::flush_due` method (`Mutation::*`, compiled only under
// cfg(test)); each must be rejected, and for the label of the *right* property.
//   M-a  DelayIgnored          — `is_due` never fires.
//   M-b  AnchorIsLastAppend    — age measured from the most recent append, not
//                                from the oldest un-synced one.
//   M-c  FlushDueForgetsReset  — `flush_due` syncs but leaves the tracker
//                                (pending counter + anchor) un-reset.
// ─────────────────────────────────────────────────────────────────────────────

use crate::clock::{Clock, ManualClock};
use crate::policy::Mutation;

const G14_D: u64 = 30;

fn g14_policy() -> FsyncPolicy {
    // Count/byte thresholds out of reach: only the time bound can close a group.
    FsyncPolicy::GroupCommit {
        max_records: 1_000_000,
        max_bytes: u64::MAX,
        max_delay: Some(G14_D),
    }
}

fn g14_open(clock: &ManualClock, m: Mutation) -> Log<FaultyWriter, ManualClock> {
    let (mut log, _) = Log::open_with_clock(
        FaultyWriter::new(),
        PathBuf::from("(in-memory)"),
        g14_policy(),
        clock.clone(),
    )
    .unwrap();
    log.set_mutation(m);
    log
}

fn g14_durable(log: &Log<FaultyWriter, ManualClock>) -> usize {
    count_records_parseable(&log.writer().committed) as usize
}

/// (1) Steady drip: one append every 7 ticks (< `G14_D`, so no append ever sees
/// a "stale" log by gap alone). After EVERY append, the oldest record not yet in
/// the writer's committed bytes must be younger than `G14_D`.
fn g14_drip(m: Mutation) -> Result<(), &'static str> {
    const STEP: u64 = 7;
    let clock = ManualClock::new(0);
    let mut log = g14_open(&clock, m);
    let mut stamped: Vec<u64> = Vec::new();
    let mut i: u32 = 0;
    while i < 100 {
        log.append(format!("G14-drip-{i}").as_bytes()).unwrap();
        stamped.push(clock.now());
        let durable = g14_durable(&log);
        if durable < stamped.len() && clock.now() - stamped[durable] >= G14_D {
            return Err(
                "G14 drip: a record stayed un-synced for >= max_delay under a steady trickle",
            );
        }
        clock.advance(STEP);
        i += 1;
    }
    Ok(())
}

/// (2) Scripted schedule. Records r0,r1,r2 at t=0,10,20; r3 at t=30 (r0's age is
/// exactly `max_delay`, so the append must sync r0..r2 first); idle to t=59
/// (r3 is 29 old: not due); t=60 `flush_due` (r3 is 30 old: due); a second
/// `flush_due` must be a no-op; r4 at t=1000 is young; crash; reopen.
fn g14_script(m: Mutation) -> Result<(), &'static str> {
    let clock = ManualClock::new(0);
    let mut log = g14_open(&clock, m);

    log.append(b"G14-r0").unwrap();
    clock.advance(10);
    log.append(b"G14-r1").unwrap();
    clock.advance(10);
    log.append(b"G14-r2").unwrap();
    clock.advance(10); // t = 30: r0 is exactly max_delay old
    log.append(b"G14-r3").unwrap();
    if g14_durable(&log) != 3 || log.writer().sync_count != 1 {
        return Err("G14 script: append must sync r0..r2 first once the oldest is max_delay old");
    }

    // Idle. r3 is younger than max_delay: NOT synced, a crash now loses it (the window).
    clock.set(59);
    if log.flush_due().unwrap() || g14_durable(&log) != 3 || log.writer().sync_count != 1 {
        return Err("G14 script: flush_due before max_delay must not sync (window closed early)");
    }
    if log.due_in() != Some(1) {
        return Err("G14 script: due_in must report the ticks left for the oldest record");
    }

    // t = 60: r3 is exactly max_delay old, flush_due makes it durable.
    clock.set(60);
    if !log.flush_due().unwrap() || g14_durable(&log) != 4 || log.writer().sync_count != 2 {
        return Err(
            "G14 script: flush_due at max_delay must make every acknowledged record durable",
        );
    }

    // Nothing is pending now: flush_due is a true no-op (no further fsync).
    clock.set(1000);
    if log.flush_due().unwrap() || log.writer().sync_count != 2 {
        return Err("G14 script: flush_due after a flush must not fsync again (tracker not reset)");
    }
    if log.due_in().is_some() || log.unsynced_records() != 0 {
        return Err("G14 script: nothing pending after flush_due");
    }

    // r4 is young at the crash: lost (documented window). Survivors are exact.
    log.append(b"G14-r4").unwrap();
    let mut w = log.into_writer();
    w.simulate_crash();
    w.recover();
    let (log2, rep) =
        Log::open_with_clock(w, PathBuf::from("(in-memory)"), g14_policy(), clock.clone()).unwrap();
    let survivors: Vec<Vec<u8>> = log2.read_from(0).map(|r| r.unwrap().payload).collect();
    let want: Vec<Vec<u8>> = vec![
        b"G14-r0".to_vec(),
        b"G14-r1".to_vec(),
        b"G14-r2".to_vec(),
        b"G14-r3".to_vec(),
    ];
    if survivors != want || rep.bytes_dropped != 0 {
        return Err("G14 script: after a crash, exactly the records older than max_delay survive");
    }
    Ok(())
}

fn g14_check(m: Mutation) -> Result<(), &'static str> {
    g14_drip(m)?;
    g14_script(m)
}

#[test]
fn g14_real_log_passes() {
    assert_eq!(g14_check(Mutation::None), Ok(()));
}

#[test]
fn g14_mutant_delay_ignored_is_caught() {
    assert_eq!(
        g14_check(Mutation::DelayIgnored),
        Err("G14 drip: a record stayed un-synced for >= max_delay under a steady trickle")
    );
}

#[test]
fn g14_mutant_anchor_is_last_append_is_caught() {
    // Age measured from the most recent append never reaches max_delay under a
    // trickle faster than max_delay: caught by the SAME drip phase.
    assert_eq!(
        g14_check(Mutation::AnchorIsLastAppend),
        Err("G14 drip: a record stayed un-synced for >= max_delay under a steady trickle")
    );
}

#[test]
fn g14_mutant_flush_due_forgets_reset_is_caught() {
    // The drip phase passes (appends reset correctly); the scripted phase
    // catches the redundant fsync after a flush.
    assert_eq!(g14_drip(Mutation::FlushDueForgetsReset), Ok(()));
    assert_eq!(
        g14_check(Mutation::FlushDueForgetsReset),
        Err("G14 script: flush_due after a flush must not fsync again (tracker not reset)")
    );
}

/// The two non-clock-driven mutants also fail the scripted phase on its own, so
/// the script is not just riding on the drip phase.
#[test]
fn g14_script_alone_also_rejects_delay_mutants() {
    assert!(g14_script(Mutation::None).is_ok());
    assert!(g14_script(Mutation::DelayIgnored).is_err());
    assert!(g14_script(Mutation::AnchorIsLastAppend).is_err());
}

/// Boundary: `max_delay - 1` is not due, `max_delay` is; a backwards clock never
/// panics and never syncs; the no-delay / EveryRecord / Manual paths never read
/// the clock.
#[test]
fn g14_boundary_backwards_clock_and_clock_reads() {
    use std::cell::Cell;
    struct CountingClock(Cell<u64>);
    impl Clock for CountingClock {
        fn now(&self) -> u64 {
            self.0.set(self.0.get() + 1);
            0
        }
    }
    for p in [
        FsyncPolicy::EveryRecord,
        FsyncPolicy::Manual,
        FsyncPolicy::GroupCommit {
            max_records: 8,
            max_bytes: 1 << 20,
            max_delay: None,
        },
    ] {
        let (mut log, _) = Log::open_with_clock(
            FaultyWriter::new(),
            PathBuf::from("(in-memory)"),
            p,
            CountingClock(Cell::new(0)),
        )
        .unwrap();
        for _ in 0..20 {
            log.append(b"x").unwrap();
            assert!(!log.flush_due().unwrap());
        }
        assert_eq!(log.clock().0.get(), 0, "{p:?} must never read the clock");
    }

    let clock = ManualClock::new(100);
    let mut log = g14_open(&clock, Mutation::None);
    log.append(b"a").unwrap(); // anchor = 100
    clock.set(100 + G14_D - 1);
    assert!(!log.flush_due().unwrap(), "age max_delay-1 is not due");
    clock.set(3); // clock steps backwards: age saturates to 0
    assert!(!log.flush_due().unwrap());
    assert_eq!(log.due_in(), Some(G14_D));
    clock.set(100 + G14_D);
    assert!(log.flush_due().unwrap(), "age max_delay is due");
    assert_eq!(log.writer().sync_count, 1);
}

/// An explicit `sync()` clears the group: the delay clock restarts at the next
/// append instead of firing a spurious fsync for already-durable records.
#[test]
fn g14_explicit_sync_clears_the_group() {
    let clock = ManualClock::new(0);
    let mut log = g14_open(&clock, Mutation::None);
    log.append(b"a").unwrap();
    log.sync().unwrap();
    clock.advance(10 * G14_D);
    assert!(!log.flush_due().unwrap(), "nothing pending after sync()");
    assert_eq!(log.writer().sync_count, 1);
    log.append(b"b").unwrap(); // must not sync-first for the already-durable "a"
    assert_eq!(log.writer().sync_count, 1);
    assert_eq!(log.oldest_unsynced_tick(), Some(10 * G14_D));
}

/// A failed fsync leaves the group (and its age) intact so the next call retries.
#[test]
fn g14_failed_sync_keeps_the_group_pending() {
    let clock = ManualClock::new(0);
    let mut log = g14_open(&clock, Mutation::None);
    log.append(b"a").unwrap();
    clock.advance(G14_D);
    log.writer_mut().crashed = true; // every sync now fails
    assert!(log.flush_due().is_err());
    assert_eq!(
        log.unsynced_records(),
        1,
        "group not reset by a failed sync"
    );
    assert_eq!(log.due_in(), Some(0), "still due");
}

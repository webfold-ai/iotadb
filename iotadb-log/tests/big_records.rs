//! Records larger than the reader's 64 KiB buffer must survive a reopen
//! (SYNTHETIC payloads).
//!
//! `MAX_LEN` (the per-record limit) is 1 GiB, but `ChunkedFileReader` walks the
//! file through a fixed 64 KiB buffer. A frame that does not fit in that buffer
//! must not be read as end-of-segment: recovery would treat it as a torn tail
//! and TRUNCATE it (and everything after it) away on open.
//!
//! The frame is `8 + payload` bytes, so the sizes that straddle the buffer are
//! around `payload = 64 KiB - 8`; the sizes named in the task (1, 60 KiB,
//! 64 KiB - 1, 64 KiB, 64 KiB + 1, 1 MiB) and that exact boundary are all run,
//! each alone and in one mixed log, through:
//!   - cold recovery (`Log::open`),
//!   - hot recovery (`Log::open_at_hot`: checkpoint sidecar, tail window
//!     verification falls back to the cold scan when a record is bigger than the
//!     window's 4 KiB record bound),
//!   - the `ChunkedFileReader` directly (from offset 0 and from a mid-log frame
//!     boundary, which is how the hot path and `DurableStore` replay use it).
//!
//! The on-disk frame is unchanged: `[len u32 BE][crc32 u32 BE][payload]`.

use iotadb_log::reader::{open_chunked_reader, open_chunked_reader_at, ReaderError, DEFAULT_BUF};
use iotadb_log::{FileWriter, FsyncPolicy, Log, HEADER_LEN, MAX_LEN};
use std::path::{Path, PathBuf};

const KIB: usize = 1024;

/// The sizes under test: the task's list, plus the exact frame-fits-buffer edge
/// (`HEADER_LEN + payload == DEFAULT_BUF`) and its neighbours.
fn sizes() -> Vec<usize> {
    let edge = DEFAULT_BUF - HEADER_LEN;
    vec![
        1,
        60 * KIB,
        64 * KIB - 1,
        64 * KIB,
        64 * KIB + 1,
        edge - 1,
        edge,
        edge + 1,
        1024 * KIB,
    ]
}

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).unwrap();
    // Tests run on parallel threads: one file per (name, thread).
    p.push(format!("{name}.{:?}", std::thread::current().id()).replace(['(', ')'], ""));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(iotadb_log::checkpoint::checkpoint_path(&p));
    p
}

fn cleanup(p: &PathBuf) {
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(iotadb_log::checkpoint::checkpoint_path(p));
}

/// A payload of `n` bytes that differs per `salt` and per position, so a
/// reader that returns the wrong bytes (not just the wrong count) is caught.
fn payload(n: usize, salt: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(salt))
        .collect()
}

/// Write `payloads` to a fresh log at `path`, sync (writes the checkpoint), drop.
/// Returns the file length.
fn write_log(path: &PathBuf, payloads: &[Vec<u8>]) -> u64 {
    let w = FileWriter::open_append(path).unwrap();
    let (mut log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(rep.valid_bytes, 0);
    for p in payloads {
        log.append(p).unwrap();
    }
    log.sync().unwrap();
    let end = log.end_offset();
    drop(log);
    assert_eq!(std::fs::metadata(path).unwrap().len(), end);
    end
}

/// Reopen through `open` and assert nothing was dropped and every record reads back.
fn assert_survives(label: &str, path: &PathBuf, payloads: &[Vec<u8>], file_len: u64, hot: bool) {
    let w = FileWriter::open_append(path).unwrap();
    let (log, rep) = if hot {
        Log::open_at_hot(w, path.clone(), FsyncPolicy::Manual)
    } else {
        Log::open(w, path.clone(), FsyncPolicy::Manual)
    }
    .unwrap_or_else(|e| panic!("{label}: open failed: {e}"));
    assert_eq!(
        rep.bytes_dropped, 0,
        "{label}: recovery dropped bytes (record treated as torn)"
    );
    assert_eq!(rep.valid_bytes, file_len, "{label}: valid_bytes");
    assert_eq!(log.end_offset(), file_len, "{label}: end_offset");
    assert_eq!(
        std::fs::metadata(path).unwrap().len(),
        file_len,
        "{label}: file was truncated by recovery"
    );
    let got: Vec<Vec<u8>> = log
        .read_from(0)
        .map(|r| {
            r.unwrap_or_else(|e| panic!("{label}: read_from: {e}"))
                .payload
        })
        .collect();
    assert_eq!(got.len(), payloads.len(), "{label}: record count");
    for (i, (g, w)) in got.iter().zip(payloads).enumerate() {
        assert!(
            g == w,
            "{label}: record {i} differs ({} vs {} bytes)",
            g.len(),
            w.len()
        );
    }
}

/// Walk the file with `ChunkedFileReader` from `start`; every record must come
/// back, then clean EOF.
fn assert_reader_walks(label: &str, path: &Path, start: u64, expect: &[Vec<u8>]) {
    let mut r = open_chunked_reader_at(path, start).unwrap();
    for (i, want) in expect.iter().enumerate() {
        match r.next_frame() {
            Ok(Some(f)) => assert!(f.payload == *want, "{label}: reader record {i} differs"),
            other => panic!(
                "{label}: reader record {i} ({} bytes): {other:?}",
                want.len()
            ),
        }
    }
    assert!(
        matches!(r.next_frame(), Ok(None)),
        "{label}: expected clean EOF after the last record"
    );
    assert!(r.at_eof());
}

#[test]
fn each_size_alone_survives_reopen_cold_and_hot() {
    for n in sizes() {
        let path = scratch(&format!("big_alone_{n}.log"));
        let ps = vec![payload(n, 1)];
        let len = write_log(&path, &ps);
        assert_eq!(len, (HEADER_LEN + n) as u64);
        assert_survives(&format!("alone {n} cold"), &path, &ps, len, false);
        assert_survives(&format!("alone {n} hot"), &path, &ps, len, true);
        assert_reader_walks(&format!("alone {n}"), &path, 0, &ps);
        cleanup(&path);
    }
}

#[test]
fn each_size_survives_with_small_records_before_and_after() {
    // small / big / small: the big frame starts mid-buffer, so the reader has to
    // carry the small tail forward AND grow for the big one; the record AFTER
    // proves nothing past it was lost either.
    for n in sizes() {
        let path = scratch(&format!("big_sandwich_{n}.log"));
        let ps = vec![
            payload(100, 2),
            payload(n, 3),
            payload(77, 4),
            payload(n, 5),
            payload(9, 6),
        ];
        let len = write_log(&path, &ps);
        assert_survives(&format!("sandwich {n} cold"), &path, &ps, len, false);
        assert_survives(&format!("sandwich {n} hot"), &path, &ps, len, true);
        assert_reader_walks(&format!("sandwich {n}"), &path, 0, &ps);
        cleanup(&path);
    }
}

#[test]
fn all_sizes_in_one_log_survive_reopen() {
    let path = scratch("big_mixed.log");
    let ps: Vec<Vec<u8>> = sizes()
        .into_iter()
        .enumerate()
        .map(|(i, n)| payload(n, i as u8))
        .collect();
    let len = write_log(&path, &ps);
    assert_survives("mixed cold", &path, &ps, len, false);
    assert_survives("mixed hot", &path, &ps, len, true);
    assert_reader_walks("mixed", &path, 0, &ps);

    // From a mid-log frame boundary, as the hot path / checkpointed replay does.
    let mut offset = 0u64;
    for (i, p) in ps.iter().enumerate() {
        assert_reader_walks(&format!("mixed from record {i}"), &path, offset, &ps[i..]);
        offset += (HEADER_LEN + p.len()) as u64;
    }
    assert_eq!(offset, len);
    cleanup(&path);
}

#[test]
fn a_big_record_that_is_really_torn_is_still_dropped() {
    // Growing the buffer must not turn a genuinely torn big frame into a record:
    // header says 1 MiB, only 100 KiB of it is on disk.
    let path = scratch("big_torn.log");
    let keep = vec![payload(50, 7), payload(70 * KIB, 8)];
    let len = write_log(&path, &keep);
    let big = payload(1024 * KIB, 9);
    let mut frame = Vec::new();
    frame.extend_from_slice(&(big.len() as u32).to_be_bytes());
    frame.extend_from_slice(&0u32.to_be_bytes()); // crc irrelevant: the bytes never all arrive
    frame.extend_from_slice(&big[..100 * KIB]);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(&frame).unwrap();
    }
    let _ = std::fs::remove_file(iotadb_log::checkpoint::checkpoint_path(&path));
    let w = FileWriter::open_append(&path).unwrap();
    let (log, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(rep.valid_bytes, len);
    assert_eq!(rep.bytes_dropped, frame.len() as u64);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    let got: Vec<Vec<u8>> = log.read_from(0).map(|r| r.unwrap().payload).collect();
    assert!(got == keep);
    cleanup(&path);
}

#[test]
fn a_big_record_with_a_bad_crc_is_a_crc_error_not_eof() {
    let path = scratch("big_badcrc.log");
    let ps = vec![payload(200 * KIB, 10)];
    write_log(&path, &ps);
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    let mut r = open_chunked_reader(&path).unwrap();
    assert!(matches!(
        r.next_frame(),
        Err(ReaderError::CrcMismatch { .. })
    ));
    cleanup(&path);
}

#[test]
fn a_header_above_max_len_is_still_invalid() {
    // The buffer growth is bounded by MAX_LEN: a length above it is rejected
    // before any allocation, not honoured.
    let path = scratch("big_overmax.log");
    std::fs::write(&path, (MAX_LEN + 1).to_be_bytes()).unwrap();
    let mut r = open_chunked_reader(&path).unwrap();
    assert!(matches!(r.next_frame(), Err(ReaderError::InvalidLength(n)) if n == MAX_LEN + 1));
    cleanup(&path);
}

#[test]
fn a_header_claiming_more_than_the_file_has_is_eof() {
    // A header claiming MAX_LEN (1 GiB) over a 12-byte file is a torn frame: Eof.
    // (The reader checks the file has the bytes before it grows the buffer, so this
    // does not allocate 1 GiB; that bound is by construction, not asserted here.)
    let path = scratch("big_lie.log");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&MAX_LEN.to_be_bytes());
    bytes.extend_from_slice(&0u32.to_be_bytes());
    bytes.extend_from_slice(&[1, 2, 3, 4]);
    std::fs::write(&path, &bytes).unwrap();
    let mut r = open_chunked_reader(&path).unwrap();
    assert!(matches!(r.next_frame(), Err(ReaderError::Eof)));
    cleanup(&path);
}

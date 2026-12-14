//! `verify_tail_window` and a length-0 frame before the checkpoint (SYNTHETIC
//! payloads).
//!
//! `[0;8]` is `len = 0, crc32 = 0`, and the CRC32 of nothing is 0, so it *looks*
//! like a valid empty frame to a walk that only checks CRCs. Recovery and the
//! read path reject length 0 (iotadb#12: a zero-filled tail is torn, not a
//! record); the hot-open tail window used to let it through.
//!
//! Is it reachable after #12? Not by a crash: a crash leaves zeros AFTER the last
//! synced byte, `Log::open` truncates them, `Log::append` refuses an empty
//! payload, and the checkpoint sidecar is only ever written at `self.end` (a
//! frame boundary after a valid prefix), so no log API puts a `[0;8]` frame before
//! a checkpoint. It IS reachable by media damage between the sync and the
//! reopen: a whole record (or run of records) inside the K-record window zeroed.
//! A record whose frame length is a multiple of 8 (here a 64-byte payload, a
//! 72-byte frame) becomes exactly nine `[0;8]` frames, each of which the old
//! window walk accepted, so `open_at_hot` trusted the checkpoint over a log whose
//! read path then fails with `InvalidLength(0)` at that record.
//!
//! These tests drive the REAL `verify_tail_window` and the REAL `open_at_hot`; the
//! negative control is the same code with the fix reverted (see the PR).

use iotadb_log::checkpoint::{checkpoint_path, verify_tail_window};
use iotadb_log::{FileWriter, FsyncPolicy, Log, HEADER_LEN};
use std::path::PathBuf;

const K: u32 = 64;
const MAX_REC: u64 = 4 * 1024;

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).unwrap();
    p.push(format!("{name}.{:?}", std::thread::current().id()).replace(['(', ')'], ""));
    cleanup(&p);
    p
}

fn cleanup(p: &PathBuf) {
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(checkpoint_path(p));
}

/// `n` records of `payload_len` bytes (distinct contents), synced (so the
/// checkpoint sidecar exists). Returns the checkpoint offset (= file length).
fn build(path: &PathBuf, n: usize, payload_len: usize) -> u64 {
    let w = FileWriter::open_append(path).unwrap();
    let (mut log, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    for i in 0..n {
        log.append(&vec![(i as u8).wrapping_add(1); payload_len])
            .unwrap();
    }
    log.sync().unwrap();
    let cp = log.end_offset();
    drop(log);
    cp
}

fn zero_record(path: &PathBuf, payload_len: usize, index: usize) {
    let frame = HEADER_LEN + payload_len;
    let mut bytes = std::fs::read(path).unwrap();
    for b in &mut bytes[index * frame..(index + 1) * frame] {
        *b = 0;
    }
    std::fs::write(path, &bytes).unwrap();
}

#[test]
fn clean_log_still_passes_the_window() {
    let path = scratch("tw_clean.log");
    let cp = build(&path, 20, 64);
    assert!(verify_tail_window(&path, cp, K, MAX_REC).unwrap());
    cleanup(&path);
}

#[test]
fn a_zeroed_record_inside_the_window_is_rejected() {
    // 64-byte payload: frame 72 = 9 x [0;8]. Zero record 12 of 20.
    let path = scratch("tw_zero_mid.log");
    let cp = build(&path, 20, 64);
    zero_record(&path, 64, 12);
    assert!(
        !verify_tail_window(&path, cp, K, MAX_REC).unwrap(),
        "a window containing length-0 frames must not verify"
    );
    cleanup(&path);
}

#[test]
fn a_zeroed_last_record_is_rejected() {
    let path = scratch("tw_zero_last.log");
    let cp = build(&path, 20, 64);
    zero_record(&path, 64, 19);
    assert!(!verify_tail_window(&path, cp, K, MAX_REC).unwrap());
    cleanup(&path);
}

#[test]
fn a_zeroed_record_whose_frame_is_not_a_multiple_of_8_was_already_rejected() {
    // Control: 50-byte payload, 58-byte frame. The zero run is not a whole number
    // of [0;8] frames, the walk falls out of step and the CRC check fails. This
    // case never depended on the fix; it pins that the fix does not break it.
    let path = scratch("tw_zero_odd.log");
    let cp = build(&path, 20, 50);
    zero_record(&path, 50, 12);
    assert!(!verify_tail_window(&path, cp, K, MAX_REC).unwrap());
    cleanup(&path);
}

#[test]
fn zero_bytes_inside_a_payload_are_not_frames() {
    // Legitimate records whose payload is 3000 zero bytes must still verify. The
    // walk jumps over payloads once aligned; before that, a window starting inside
    // a zero payload slides over its `[0;8]` runs. (Red on main for the same
    // reason as the others, from the other side: it false-aligned on those zeros
    // and then rejected a valid log, forcing a needless cold scan.)
    let path = scratch("tw_zero_payload.log");
    let w = FileWriter::open_append(&path).unwrap();
    let (mut log, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
    for i in 0..80usize {
        let p = if i % 3 == 0 {
            vec![0u8; 3000]
        } else {
            vec![(i as u8) | 1; 100]
        };
        log.append(&p).unwrap();
    }
    log.sync().unwrap();
    let cp = log.end_offset();
    drop(log);
    // Every window size, so the start lands at a different place in the (zero-heavy)
    // log each time, including inside a zero payload.
    for k in 1..=K {
        assert!(verify_tail_window(&path, cp, k, MAX_REC).unwrap(), "k={k}");
    }
    cleanup(&path);
}

#[test]
fn hot_open_does_not_trust_a_checkpoint_over_a_zeroed_record() {
    // End to end through the real open path: the checkpoint says "all good", the
    // log has a zeroed record in the window. Hot open must fall back to the cold
    // scan, truncate at the zero frame (the same rule recovery and the read path
    // apply), and leave a log whose read path is error-free.
    let path = scratch("tw_hot_open.log");
    let cp = build(&path, 20, 64);
    let frame = (HEADER_LEN + 64) as u64;
    zero_record(&path, 64, 12);

    let w = FileWriter::open_append(&path).unwrap();
    let (log, rep) = Log::open_at_hot(w, path.clone(), FsyncPolicy::Manual).unwrap();
    assert_eq!(
        rep.valid_bytes,
        12 * frame,
        "valid prefix ends at the zeroed record"
    );
    assert_eq!(rep.bytes_dropped, cp - 12 * frame);
    let got: Vec<_> = log.read_from(0).collect();
    assert_eq!(got.len(), 12);
    assert!(
        got.iter().all(|r| r.is_ok()),
        "read path must be error-free after a clean-reported open"
    );
    cleanup(&path);
}

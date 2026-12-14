//! `store_cross_proc_child` — child binary for the cross-process durable-store tests.
//!
//! Two modes:
//!   --append <path> <count>     : open an existing framed log, append `count` records
//!                                  (GroupCommit policy), exit.
//!   --append-torn <path>        : open an existing framed log, append one valid record
//!                                  followed by a deliberately-torn tail (no fsync), exit.
//!
//! Run from the `store_cross_proc.rs` integration test in `tests/`.

use std::env;
use std::path::PathBuf;
use std::process::exit;

use iotadb::workflow::replay::{Event, EventType};
use iotadb::workflow::store::DurableStore;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "usage: {} (--append <path> <count>) | (--append-torn <path>)",
            args.first()
                .map(String::as_str)
                .unwrap_or("store_cross_proc_child")
        );
        exit(2);
    }
    match args[1].as_str() {
        "--append" => {
            if args.len() != 4 {
                eprintln!("--append requires <path> <count>");
                exit(2);
            }
            let path = PathBuf::from(&args[2]);
            let count: u64 = args[3].parse().expect("count must be an integer");
            do_append(&path, count);
        }
        "--append-torn" => {
            if args.len() != 3 {
                eprintln!("--append-torn requires <path>");
                exit(2);
            }
            let path = PathBuf::from(&args[2]);
            do_append_torn(&path);
        }
        other => {
            eprintln!("unknown mode: {other}");
            exit(2);
        }
    }
}

fn do_append(path: &std::path::Path, count: u64) {
    let mut s = DurableStore::open(path).expect("open");
    let mut i: u64 = 0;
    while i < count {
        // Use unique event ids so the parent's tail sees the new records
        // (parent's seed already used eids 1..=N; we start at N+1).
        let ev = Event::new(i as i64 + 10_000, EventType::WorkflowExecutionStarted);
        s.append("wf-cross", ev).expect("append");
        i += 1;
    }
    // GroupCommit will close at 256 records, but we don't force a sync here;
    // the parent tails on `current_len` so it'll see records as they're fsynced.
    // For determinism in the test we DO want all records visible by exit, so
    // we force one final sync via drop (which closes the writer — equivalent).
    drop(s);
}

fn do_append_torn(path: &std::path::Path) {
    use std::fs::OpenOptions;
    use std::io::Write;
    let mut s = DurableStore::open(path).expect("open");
    // One valid record via the framed path.
    let ev = Event::new(99_999, EventType::WorkflowExecutionStarted);
    s.append("wf-cross", ev).expect("append valid");
    drop(s);
    // Then a hand-written torn tail (no fsync) — a partial header that's
    // clearly invalid (length=0xFFFFFFFF > MAX_LEN, plus garbage payload).
    let mut f = OpenOptions::new()
        .create(false)
        .append(true)
        .open(path)
        .expect("open append");
    f.write_all(&0xFFFF_FFFFu32.to_be_bytes()).unwrap();
    f.write_all(&0xDEAD_BEEFu32.to_be_bytes()).unwrap();
    f.write_all(b"torn-tail-bytes").unwrap();
    // Deliberately do NOT fsync — simulate kill -9 mid-append.
}

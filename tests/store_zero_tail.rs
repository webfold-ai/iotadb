//! `DurableStore::open` over a zero-filled tail (G3b; SYNTHETIC inputs).
//!
//! A crash can leave the file extended with zeros before the data lands. The
//! store must truncate that tail and keep exactly the records before it, then
//! accept new appends: the same rule `sangdb-log`'s read path and the saga
//! reference `frame::recover` apply (a length-0 frame is torn, not a record).
//! The log-level differential lives in `sangdb-log/tests/zero_tail.rs`.

use std::io::Write;
use std::path::PathBuf;

use sangdb::workflow::replay::{Event, EventType};
use sangdb::workflow::store::DurableStore;

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).ok();
    p.push(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn zero_tail_case(zeros: usize) {
    const N: u64 = 5;
    let path = scratch(&format!("store_zero_tail_{zeros}.kvlog"));
    {
        let mut s = DurableStore::open(&path).unwrap();
        for id in 1..=N {
            s.append(
                "wf-zt",
                Event::new(id as i64, EventType::WorkflowExecutionStarted),
            )
            .unwrap();
        }
    }
    let valid_len = std::fs::metadata(&path).unwrap().len();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(&vec![0u8; zeros]).unwrap();
        f.sync_all().unwrap();
    }
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        valid_len + zeros as u64
    );

    // open succeeds, keeps exactly N records, truncates the zeros.
    let mut s =
        DurableStore::open(&path).unwrap_or_else(|e| panic!("open on {zeros}-byte zero tail: {e}"));
    assert_eq!(
        s.history("wf-zt").len(),
        N as usize,
        "zeros={zeros}: exactly N records"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        valid_len,
        "zeros={zeros}: tail truncated"
    );

    // append then reopen keeps N+1.
    s.append(
        "wf-zt",
        Event::new(N as i64 + 1, EventType::WorkflowExecutionStarted),
    )
    .unwrap();
    drop(s);
    let s = DurableStore::open(&path).unwrap();
    assert_eq!(
        s.history("wf-zt").len(),
        N as usize + 1,
        "zeros={zeros}: N+1 after append + reopen"
    );
    drop(s);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn store_open_truncates_a_zero_tail_of_8() {
    zero_tail_case(8);
}

#[test]
fn store_open_truncates_a_zero_tail_of_16() {
    zero_tail_case(16);
}

#[test]
fn store_open_truncates_a_zero_tail_of_4096() {
    zero_tail_case(4096);
}

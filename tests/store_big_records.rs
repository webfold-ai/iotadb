//! `DurableStore::open` over records larger than the log reader's 64 KiB buffer
//! (SYNTHETIC events).
//!
//! `iotadb-log`'s `MAX_LEN` is 1 GiB per record, but its `ChunkedFileReader` used a
//! fixed 64 KiB buffer and answered "end of segment" for a frame that did not fit:
//! recovery then truncated the record away, and the store's own replay loop
//! (`while let Ok(Some(frame)) = reader.next_frame()`) silently stopped there.
//! Every event after the big one was lost on reopen. The log-level cases live in
//! `iotadb-log/tests/big_records.rs`; this is the store on top.
//!
//! A big record is an event with a big `timer_id`; the framed record is the
//! `S\t{wf}:{id}\t{tag}|{ref}|{timer_id}` line, so the framed payload is the
//! `timer_id` length plus a few dozen bytes. The sweep around 64 KiB covers every
//! payload size from 64 KiB - 100 to 64 KiB + 100.

use std::path::PathBuf;

use iotadb::workflow::replay::{Event, EventType};
use iotadb::workflow::store::DurableStore;

const KIB: usize = 1024;

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).ok();
    p.push(name);
    cleanup(&p);
    p
}

fn cleanup(p: &PathBuf) {
    let _ = std::fs::remove_file(p);
    let mut cp = p.clone().into_os_string();
    cp.push(".checkpoint");
    let _ = std::fs::remove_file(PathBuf::from(cp));
}

/// A timer id of `n` bytes (alphanumeric: it rides in a `|`-separated text line).
fn timer(n: usize, salt: usize) -> String {
    (0..n)
        .map(|i| (b'a' + ((i * 7 + salt) % 26) as u8) as char)
        .collect()
}

fn same(label: &str, got: &Event, want: &Event) {
    assert_eq!(got.event_id, want.event_id, "{label}: event_id");
    assert_eq!(got.kind, want.kind, "{label}: kind");
    assert_eq!(got.ref_id, want.ref_id, "{label}: ref_id");
    assert!(
        got.timer_id == want.timer_id,
        "{label}: timer_id ({} vs {} bytes)",
        got.timer_id.len(),
        want.timer_id.len()
    );
}

/// small, big, small, big, small — appended, synced, dropped, reopened twice
/// (the second open is the hot path: checkpoint sidecar present).
fn big_case(label: &str, timer_len: usize) {
    let path = scratch(&format!("store_big_{label}.kvlog"));
    let events: Vec<Event> = vec![
        Event::new(1, EventType::WorkflowExecutionStarted),
        Event::new(2, EventType::TimerStarted)
            .refer(7)
            .timer(&timer(timer_len, 1)),
        Event::new(3, EventType::WorkflowExecutionStarted),
        Event::new(4, EventType::TimerStarted)
            .refer(9)
            .timer(&timer(timer_len, 2)),
        Event::new(5, EventType::WorkflowExecutionStarted),
    ];
    {
        let mut s = DurableStore::open(&path).unwrap();
        for e in &events {
            s.append("wf-big", e.clone()).unwrap();
        }
        s.sync().unwrap();
    }
    let len = std::fs::metadata(&path).unwrap().len();
    for pass in 0..2 {
        let label = format!("{label} reopen#{pass}");
        let s = DurableStore::open(&path).unwrap_or_else(|e| panic!("{label}: open: {e}"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            len,
            "{label}: file truncated by recovery"
        );
        let h = s.history("wf-big");
        assert_eq!(h.len(), events.len(), "{label}: events lost on reopen");
        for (i, (g, w)) in h.iter().zip(&events).enumerate() {
            same(&format!("{label} event {i}"), g, w);
        }
    }
    cleanup(&path);
}

#[test]
fn store_keeps_the_task_sizes_across_reopen() {
    for (label, n) in [
        ("1", 1),
        ("60k", 60 * KIB),
        ("64k_minus_1", 64 * KIB - 1),
        ("64k", 64 * KIB),
        ("64k_plus_1", 64 * KIB + 1),
        ("1m", 1024 * KIB),
    ] {
        big_case(label, n);
    }
}

#[test]
fn store_keeps_every_size_around_the_64k_buffer_edge() {
    // The framed payload is timer_id + ~30 bytes, so this window straddles the
    // point where `HEADER_LEN + payload` crosses 64 KiB.
    for n in (64 * KIB - 100)..=(64 * KIB + 100) {
        big_case(&format!("edge_{n}"), n);
    }
}

//! Synthetic local durable event-log admission benchmark. Creates and removes its
//! own temporary directory; no network or existing data is read.
use iotadb::event_log::{EventLog, NewEvent};
use std::time::Instant;
fn main() {
    let exact = std::env::args().any(|s| s == "exact");
    let root =
        std::env::temp_dir().join(format!("iotadb-exact-retry-bench-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("events.log");
    let events: Vec<_> = (0..1000)
        .map(|i| NewEvent {
            stream: format!("synthetic-{}", i % 17),
            id: format!("event-{i}"),
            data: vec![(i % 251) as u8; 4096],
        })
        .collect();
    let mut log = EventLog::open(&path).unwrap();
    let fresh = events.clone();
    let start = Instant::now();
    let got = if exact {
        log.append_exact(fresh)
    } else {
        log.append(fresh)
    }
    .unwrap();
    let fresh_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(got.len(), 1000);
    assert!(got
        .iter()
        .enumerate()
        .all(|(i, r)| r.rev == i as u64 + 1 && !r.duplicate));
    let before = std::fs::read(&path).unwrap();
    drop(log);
    let mut log = EventLog::open(&path).unwrap();
    let retry: Vec<_> = events.iter().rev().cloned().collect();
    let start = Instant::now();
    let got = if exact {
        log.append_exact(retry)
    } else {
        log.append(retry)
    }
    .unwrap();
    let retry_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(got.len(), 1000);
    assert!(got
        .iter()
        .enumerate()
        .all(|(i, r)| r.rev == 1000 - i as u64 && r.duplicate));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let read = log.read(0, None, 1000).unwrap();
    assert_eq!(read.len(), events.len());
    for (a, b) in read.iter().zip(&events) {
        assert_eq!((&a.stream, &a.id, &a.data), (&b.stream, &b.id, &b.data));
    }
    println!("exact={exact} rows=1000 bytes=4096000 fresh_ms={fresh_ms:.3} retry_ms={retry_ms:.3} journal_bytes={} verified_revisions=1000",before.len());
    drop(log);
    std::fs::remove_dir_all(root).unwrap();
}

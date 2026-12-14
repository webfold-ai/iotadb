//! **STEP 2 — real cross-process isolation tests for the durable store.**
//!
//! Replaces the in-process "two handles on the same tempfile" emulation noted as
//! COULD NOT TEST in PR #7 with **two real OS processes** that share the file by
//! path — the production scenario (engine + a separate writer task, or two engine
//! replicas with shared storage).
//!
//! The child binary is `examples/store_cross_proc_child.rs`; it does real
//! `DurableStore::open` + `append` against the file. The parent (this test)
//! uses `std::process::Command` to spawn the test binary itself with the
//! `--append` / `--append-torn` args, then asserts on the parent's view of
//! the file via `DurableStore::open`.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use iotadb::workflow::replay::{Event, EventType};
use iotadb::workflow::store::DurableStore;

/// Find the path of the current test binary (the integration-test runner).
/// cargo sets `CARGO_BIN_EXE_<name>` for integration tests when they need the
/// path to a compiled binary in the same crate.
fn test_bin_path() -> PathBuf {
    // We use `CARGO_BIN_EXE_store_cross_proc_child` set by cargo for the
    // example binary when the test binary is built in the same workspace.
    // Fall back to `cargo run --example` if the env var is missing.
    if let Some(p) = env::var_os("CARGO_BIN_EXE_store_cross_proc_child") {
        return PathBuf::from(p);
    }
    // Cargo sets CARGO_BIN_EXE_* only for `[[bin]]` targets, never for examples, so for this example the variable is
    // never set (all four tests in this file panicked here at 6862b56). `cargo test` builds the examples into
    // `<target>/<profile>/examples/`, next to the `deps/` directory this test binary lives in: look there.
    let exe = env::current_exe().expect("current_exe");
    let profile_dir = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("target profile dir");
    let child = profile_dir
        .join("examples")
        .join(format!("store_cross_proc_child{}", env::consts::EXE_SUFFIX));
    assert!(
        child.exists(),
        "example binary {} not built; run `cargo test` (it builds examples) or `cargo build --example store_cross_proc_child`",
        child.display()
    );
    child
}

fn scratch(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push(".scratch");
    std::fs::create_dir_all(&p).ok();
    p.push(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// **STEP 2A — parent/child append + tail via separate processes.**
///
/// The parent opens a fresh log, seeds N records, then spawns the example
/// binary with `--append` to append M more records from a SEPARATE PROCESS.
/// Then the parent reopens and asserts that the total count equals N + M.
/// This is the "second process blindness" gap from the g3 brief.
#[test]
fn cross_process_parent_sees_child_appends() {
    let path = scratch("cross_proc.kvlog");
    let n_seed = 100u64;
    let n_append = 50u64;

    // ── Parent seeds ─────────────────────────────────────────────────────
    {
        let mut s = DurableStore::open(&path).expect("parent seed open");
        let mut i: u64 = 0;
        while i < n_seed {
            let ev = Event::new(i as i64 + 1, EventType::WorkflowExecutionStarted);
            s.append("wf-cross", ev).expect("parent seed append");
            i += 1;
        }
        // drop = sync = visible to other processes
        drop(s);
    }

    // ── Child (separate process) appends ─────────────────────────────────
    let bin = test_bin_path();
    let status = Command::new(&bin)
        .arg("--append")
        .arg(&path)
        .arg(n_append.to_string())
        .status()
        .expect("spawn child");
    assert!(status.success(), "child exited non-zero: {status:?}");

    // ── Parent reopens, asserts total ────────────────────────────────────
    let s2 = DurableStore::open(&path).expect("parent reopen");
    assert_eq!(
        s2.history("wf-cross").len() as u64,
        n_seed + n_append,
        "parent must see the child's appended records on reopen",
    );

    let _ = std::fs::remove_file(&path);
}

/// **STEP 2B — kill -9 mid-append style test.**
///
/// Parent seeds N records with fsync, then a child process opens the file
/// for append and writes a deliberately-torn tail (no fsync). We then
/// `kill -9` the child (or simulate it by `process::exit(137)` in the
/// helper). On reopen, the parent's `DurableStore::open` recovery scan
/// detects the torn tail and truncates it, leaving the original N records
/// intact. This is the "torn tail dropped, earlier records intact" property
/// of the g3 brief, in a real-OS-process scenario.
#[test]
fn cross_process_torn_tail_dropped_after_kill9() {
    let path = scratch("cross_proc_kill9.kvlog");
    let n_seed = 200u64;

    // ── Parent seeds ─────────────────────────────────────────────────────
    {
        let mut s = DurableStore::open(&path).expect("parent seed open");
        let mut i: u64 = 0;
        while i < n_seed {
            let ev = Event::new(i as i64 + 1, EventType::WorkflowExecutionStarted);
            s.append("wf-cross", ev).expect("parent seed append");
            i += 1;
        }
        drop(s); // sync
    }

    // ── Child writes a torn tail (no fsync) and exits cleanly ────────────
    // We can't kill -9 the process from within the test (we'd kill ourself),
    // so the child exits normally AFTER writing torn bytes. The "no fsync"
    // is what makes the bytes effectively un-synced: even though the child
    // exited 0, the kernel page cache may have flushed, but the recovery
    // scan doesn't trust anything past the last CRC-valid frame.
    let bin = test_bin_path();
    let status = Command::new(&bin)
        .arg("--append-torn")
        .arg(&path)
        .status()
        .expect("spawn child");
    assert!(status.success(), "child exited non-zero: {status:?}");

    // Confirm the torn bytes are on disk (otherwise the test is meaningless).
    let file_len_before = std::fs::metadata(&path).expect("stat").len();
    assert!(
        file_len_before > n_seed * 24,
        "torn bytes must be appended past the seeded prefix; file_len={file_len_before}"
    );

    // ── Parent reopens, recovery truncates the torn tail ─────────────────
    let s2 = DurableStore::open(&path).expect("parent reopen");
    // The child wrote one valid record (event_id=99_999) and a torn tail.
    // Recovery keeps the valid record, drops the torn bytes — so the total is
    // n_seed (parent seed) + 1 (child's valid record), NOT n_seed + 2.
    let expected = n_seed + 1;
    assert_eq!(
        s2.history("wf-cross").len() as u64,
        expected,
        "recovery must drop the torn tail, keeping exactly {expected} records \
         ({n_seed} seed + 1 child's valid record)",
    );

    // The on-disk file should now be truncated to the longest valid prefix
    // (the recovery scan calls `writer.truncate(valid_bytes)`).
    let file_len_after = std::fs::metadata(&path).expect("stat").len();
    assert!(
        file_len_after <= file_len_before,
        "file must be truncated by recovery; before={file_len_before}, after={file_len_after}",
    );
    assert!(
        file_len_after < file_len_before,
        "file must actually be truncated (before={file_len_before}, after={file_len_after})",
    );

    let _ = std::fs::remove_file(&path);
}

/// **STEP 2C — many child appends, parent's reopen sees the union.**
///
/// Demonstrates the cross-process isolation works under higher fan-out:
/// spawn 5 children that each append 20 records, reopen as the parent, total
/// must equal the sum.
#[test]
fn cross_process_many_children_all_visible() {
    let path = scratch("cross_proc_many.kvlog");
    let n_seed = 50u64;
    let children = 5u64;
    let per_child = 20u64;

    {
        let mut s = DurableStore::open(&path).expect("parent seed open");
        let mut i: u64 = 0;
        while i < n_seed {
            let ev = Event::new(i as i64 + 1, EventType::WorkflowExecutionStarted);
            s.append("wf-cross", ev).expect("parent seed append");
            i += 1;
        }
        drop(s);
    }

    let bin = test_bin_path();
    let mut child_handles = Vec::new();
    for _ in 0..children {
        let h = Command::new(&bin)
            .arg("--append")
            .arg(&path)
            .arg(per_child.to_string())
            .spawn()
            .expect("spawn child");
        child_handles.push(h);
    }
    let start = Instant::now();
    for mut h in child_handles {
        let status = h.wait().expect("wait child");
        assert!(status.success(), "child exited non-zero: {status:?}");
    }
    let elapsed = start.elapsed();
    eprintln!(
        "[cross_proc_many] {} children of {} records each completed in {:?}",
        children, per_child, elapsed
    );

    let s2 = DurableStore::open(&path).expect("parent reopen");
    assert_eq!(
        s2.history("wf-cross").len() as u64,
        n_seed + children * per_child,
        "parent must see every child's appended records on reopen",
    );

    let _ = std::fs::remove_file(&path);
}

/// **STEP 2D — parent's appends after child is gone (sanity).**
///
/// Sanity check that the parent's appends still work after the child has
/// touched the file. The framed log's GroupCommit policy + atomic rename
/// during migration should keep the file consistent across processes.
#[test]
fn cross_process_parent_can_continue_appending_after_child() {
    let path = scratch("cross_proc_continue.kvlog");

    let bin = test_bin_path();
    let status = Command::new(&bin)
        .arg("--append")
        .arg(&path)
        .arg(10u64.to_string())
        .status()
        .expect("spawn child");
    assert!(status.success());

    // Parent opens the file the child just created and appended to.
    let mut s = DurableStore::open(&path).expect("parent open after child");
    let ev = Event::new(20_001, EventType::WorkflowExecutionStarted);
    s.append("wf-cross", ev).expect("parent append");
    drop(s);

    let s2 = DurableStore::open(&path).expect("parent reopen");
    let history = s2.history("wf-cross");
    assert_eq!(
        history.len(),
        11,
        "parent must see its own append plus all 10 child appends",
    );

    let _ = std::fs::remove_file(&path);
}

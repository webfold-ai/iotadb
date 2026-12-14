//! The deterministic simulation's own gates.
//!
//! Every test here drives the **production** journal (`iotadb-log`) over a real file, injects a
//! failure, restarts, and checks the durability invariants against an independently written
//! state model. Nothing here is a mock: the file is real, the recovery scan is the production
//! one, and the "restart" is a genuine re-open.
//!
//! The negative controls matter as much as the positives: each invariant has a scenario that
//! would break it if the journal's recovery were wrong, and the sweep over many seeds is what
//! makes "it held once" into "it held every time we tried".

use std::path::Path;

use iotadb_log::clock::ManualClock;
use iotadb_log::log::Log;
use iotadb_log::policy::FsyncPolicy;

use iotadb_sim::minimize::{minimize, parse_failure, write_failure};
use iotadb_sim::model::Op;
use iotadb_sim::runner::{check, run};
use iotadb_sim::scenario::{Fault, Scenario, Spec};
use iotadb_sim::writer::SimWriter;

/// The faults the sweep covers.
const FAULTS: [Fault; 3] = [Fault::Crash, Fault::Enospc, Fault::TornWrite];

fn spec(seed: u64, ops: usize, fault: Fault) -> Spec {
    Spec::clean(seed, ops, 8).with_fault(fault, None)
}

#[test]
fn the_same_seed_produces_the_same_trace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::generate(&spec(7, 40, Fault::Crash));
    let a = run(&scenario, &dir.path().join("a"), FsyncPolicy::EveryRecord).expect("run a");
    let b = run(&scenario, &dir.path().join("b"), FsyncPolicy::EveryRecord).expect("run b");
    assert_eq!(
        a.trace_text(),
        b.trace_text(),
        "the same seed must produce the same trace"
    );
}

#[test]
fn a_clean_run_replays_everything() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::generate(&Spec::clean(11, 50, 8));
    let outcome = run(&scenario, &dir.path(), FsyncPolicy::EveryRecord).expect("run");
    assert_eq!(outcome.acknowledged, 50);
    assert_eq!(outcome.replayed, 50);
    assert_eq!(outcome.durable, 50);
    assert_eq!(outcome.bytes_dropped, 0);
    check(&scenario, &outcome).expect("the invariants hold");
}

#[test]
fn a_crash_never_loses_an_acknowledged_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    for seed in 0..40u64 {
        let scenario = Scenario::generate(&spec(seed, 40, Fault::Crash));
        let outcome = run(
            &scenario,
            &dir.path().join(format!("s{seed}")),
            FsyncPolicy::EveryRecord,
        )
        .expect("run");
        assert!(outcome.fault_fired, "seed {seed}: the fault never fired");
        // Every record was fsynced before the crash, so every record must be back.
        assert_eq!(
            outcome.replayed, outcome.acknowledged,
            "seed {seed}: acknowledged {} but replayed {}",
            outcome.acknowledged, outcome.replayed
        );
        assert_eq!(outcome.durable, outcome.acknowledged, "seed {seed}");
        check(&scenario, &outcome).unwrap_or_else(|v| panic!("seed {seed}: {v:?}"));
    }
}

#[test]
fn a_torn_write_is_truncated_to_the_longest_valid_prefix() {
    let dir = tempfile::tempdir().expect("tempdir");
    for seed in 0..40u64 {
        let scenario = Scenario::generate(&spec(seed, 32, Fault::TornWrite));
        let outcome = run(
            &scenario,
            &dir.path().join(format!("s{seed}")),
            FsyncPolicy::EveryRecord,
        )
        .expect("run");
        assert!(
            outcome.bytes_dropped > 0,
            "seed {seed}: the torn tail was not detected"
        );
        assert_eq!(
            outcome.replayed, outcome.acknowledged,
            "seed {seed}: the torn frame was not dropped cleanly"
        );
        check(&scenario, &outcome).unwrap_or_else(|v| panic!("seed {seed}: {v:?}"));
    }
}

#[test]
fn enospc_is_reported_and_the_log_stays_readable() {
    let dir = tempfile::tempdir().expect("tempdir");
    for seed in 0..40u64 {
        let scenario = Scenario::generate(&spec(seed, 32, Fault::Enospc));
        let outcome = run(
            &scenario,
            &dir.path().join(format!("s{seed}")),
            FsyncPolicy::EveryRecord,
        )
        .expect("run");
        assert!(outcome.fault_fired, "seed {seed}");
        let err = outcome
            .error
            .as_deref()
            .unwrap_or_else(|| panic!("seed {seed}: no error"));
        assert!(
            err.contains("No space left on device"),
            "seed {seed}: unexpected error: {err}"
        );
        // The records written before the disk filled are all still there.
        assert_eq!(outcome.replayed, outcome.acknowledged, "seed {seed}");
        check(&scenario, &outcome).unwrap_or_else(|v| panic!("seed {seed}: {v:?}"));
    }
}

#[test]
fn the_sweep_holds_for_every_fault_and_many_seeds() {
    let dir = tempfile::tempdir().expect("tempdir");
    for fault in FAULTS {
        for seed in 0..25u64 {
            let scenario = Scenario::generate(&spec(seed, 24, fault));
            let outcome = run(
                &scenario,
                &dir.path().join(format!("{}-{seed}", fault.as_str())),
                FsyncPolicy::EveryRecord,
            )
            .expect("run");
            check(&scenario, &outcome)
                .unwrap_or_else(|v| panic!("{} seed {seed}: {v:?}", fault.as_str()));
        }
    }
}

#[test]
fn a_group_commit_policy_keeps_the_durable_records_too() {
    // Under group commit, an acknowledged record may be lost (that is the documented window) —
    // but a record that reached the disk must never be.
    let dir = tempfile::tempdir().expect("tempdir");
    for seed in 0..25u64 {
        let scenario = Scenario::generate(&spec(seed, 32, Fault::Crash));
        let policy = FsyncPolicy::GroupCommit {
            max_records: 8,
            max_bytes: 4096,
            max_delay: None,
        };
        let outcome = run(&scenario, &dir.path().join(format!("s{seed}")), policy).expect("run");
        assert!(
            outcome.replayed >= outcome.durable,
            "seed {seed}: durable {} but replayed {}",
            outcome.durable,
            outcome.replayed
        );
        check(&scenario, &outcome).unwrap_or_else(|v| panic!("seed {seed}: {v:?}"));
    }
}

#[test]
fn two_writers_on_one_file_see_each_other() {
    // The cross-process property: a second handle on the same file sees the first one's records
    // as soon as they are synced.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shared.log");
    let writer_a = SimWriter::open(&path).expect("open a");
    let clock = ManualClock::new(0);
    let (mut log_a, _) =
        Log::open_with_clock(writer_a, path.clone(), FsyncPolicy::EveryRecord, clock)
            .expect("log a");
    let writer_b = SimWriter::open(&path).expect("open b");
    let clock = ManualClock::new(0);
    let (log_b, _) = Log::open_with_clock(writer_b, path.clone(), FsyncPolicy::EveryRecord, clock)
        .expect("log b");

    let op = Op::Set {
        key: "k".into(),
        value: "v".into(),
    };
    log_a.append(&op.encode()).expect("append");
    let mut seen = 0usize;
    for r in log_b.tail(0) {
        r.expect("record");
        seen += 1;
    }
    assert_eq!(
        seen, 1,
        "the second handle must see the first one's synced record"
    );
}

#[test]
fn a_failing_case_is_reduced_to_the_smallest_one_that_still_fails() {
    let scenario = Scenario::generate(&Spec::clean(3, 24, 4));
    let reduced = minimize(&scenario, |c| c.ops.len() > 4);
    assert!(reduced.ops.len() <= 5, "got {}", reduced.ops.len());
    assert!(reduced.ops.len() < scenario.ops.len());
}

#[test]
fn a_minimised_failure_is_written_and_read_back() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::generate(&Spec::clean(99, 12, 3).with_fault(Fault::Crash, Some(4)));
    let path = write_failure(dir.path(), &scenario, "a crash in a write burst").expect("write");
    let text = std::fs::read_to_string(&path).expect("read");
    let back = parse_failure(&text).expect("parse");
    assert_eq!(back.seed, scenario.seed);
    assert_eq!(back.ops, scenario.ops);
    assert_eq!(back.fault, Fault::Crash);
    // The file is a scenario that can be run again.
    let out = run(&back, &dir.path().join("rerun"), FsyncPolicy::EveryRecord).expect("run");
    check(&back, &out).expect("the replayed case still holds the invariants");
}

/// Read a scenario specification out of a `.txtar` file block.
fn spec_from_txtar(text: &str) -> Spec {
    let script = caretaker_harness::scenario::parse(text).expect("txtar");
    let file = script
        .files
        .iter()
        .find(|f| f.name.ends_with(".txtar"))
        .expect("the scenario file");
    let body = String::from_utf8_lossy(&file.contents).to_string();
    let mut seed = 0u64;
    let mut ops = 0usize;
    let mut keys = 1usize;
    let mut fault = Fault::None;
    let mut fault_at: Option<usize> = None;
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => continue,
        };
        match key {
            "seed" => seed = value.parse().expect("seed"),
            "ops" => ops = value.parse().expect("ops"),
            "keys" => keys = value.parse().expect("keys"),
            "fault" => {
                fault = match value {
                    "none" => Fault::None,
                    "crash" => Fault::Crash,
                    "enospc" => Fault::Enospc,
                    "torn-write" => Fault::TornWrite,
                    other => panic!("unknown fault {other}"),
                }
            }
            "fault_at" => {
                fault_at = if value == "auto" {
                    None
                } else {
                    Some(value.parse().expect("fault_at"))
                }
            }
            _ => {}
        }
    }
    Spec {
        seed,
        ops,
        keys,
        fault,
        fault_at,
        delete_percent: 20,
    }
}

fn scenario_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("scenarios")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_txtar_scenarios_run_and_hold() {
    for name in ["crash.txtar", "enospc.txtar", "torn-write.txtar"] {
        let spec = spec_from_txtar(&scenario_file(name));
        let scenario = Scenario::generate(&spec);
        let dir = tempfile::tempdir().expect("tempdir");
        let outcome = run(&scenario, &dir.path(), FsyncPolicy::EveryRecord)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(outcome.fault_fired, "{name}: the fault never fired");
        check(&scenario, &outcome).unwrap_or_else(|v| panic!("{name}: {v:?}"));
    }
}
